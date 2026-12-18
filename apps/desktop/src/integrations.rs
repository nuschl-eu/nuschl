// SPDX-License-Identifier: EUPL-1.2
//! Integration surfaces drawn above the voice status: a bot publishes a
//! small, closed set of nodes and this file draws them with native widgets.
//! Nothing is fetched or executed; icons come from the client's own set.
//!
//! The progress bar is interpolated from the snapshot's position and the
//! time since it arrived, so a playing song needs no per-second message. A
//! one-second timer repaints while any surface advances.
//!
//! Two cards at most sit between the channel list and the voice status, so the
//! list gives up the height they take. Hiding one is the user's choice and
//! lasts for the session. The integrations picker brings hidden cards back.
use std::time::Duration;

use gpui_kit::{prelude::*, *};
use nuschl_client::client::ReceivedSurface;
use nuschl_core::integration::{Button, Icon, Node, Style};
use nuschl_session::{connection::Command, model::permission as perm};

use crate::{layout, state::Desktop, theme::*};

impl Desktop {
    /// Starts the repaint timer for a playing card, if one is not running.
    pub fn animate_surfaces(&mut self, cx: &mut Context<Self>) {
        if self.surface_timer || !advancing(self) {
            return;
        }
        self.surface_timer = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let more = this.update(cx, |this, cx| {
                    this.client.set_time(crate::state::monotonic_ms());
                    let more = advancing(this);
                    this.surface_timer = more;
                    cx.notify();
                    more
                });
                if !matches!(more, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }
}

fn advancing(this: &Desktop) -> bool {
    this.client.servers.iter().enumerate().any(|(index, _)| {
        this.client.surfaces(index).iter().any(|entry| {
            !this.dismissed_surfaces.contains(&key(this, index, entry))
                && entry.surface.nodes.iter().any(|node| {
                    matches!(
                        node,
                        Node::Progress {
                            advancing: true,
                            duration_ms,
                            ..
                        } if *duration_ms > 0
                    )
                })
        })
    })
}

/// Cards drawn at once. A bot publishes one; a second bot's card stacks above
/// the voice status, and the rest wait until one is hidden.
pub const MAX_CARDS: usize = 2;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Sender {
    Account(u32),
    Presence(u64),
}

/// Dismissals follow registered accounts across reconnects. A guest has a
/// distinct identity for each presence.
pub(crate) type SurfaceKey = (String, Sender, u32);

pub(crate) fn surface_key(server: &str, entry: &ReceivedSurface) -> SurfaceKey {
    let sender = entry
        .sender_user_id
        .map_or(Sender::Presence(entry.sender_instance), Sender::Account);
    (server.to_owned(), sender, entry.surface.id)
}

/// The cards of server `index` the user wants to see, above the voice status.
/// A card the user hid takes no room at all; the picker in the voice card
/// header brings it back.
pub fn cards(this: &Desktop, index: usize, cx: &mut Context<Desktop>) -> Vec<AnyElement> {
    let surfaces = this.client.surfaces(index);
    surfaces
        .iter()
        .filter(|entry| !this.dismissed_surfaces.contains(&key(this, index, entry)))
        .take(MAX_CARDS)
        .map(|entry| card(this, index, entry, key(this, index, entry), cx))
        .collect()
}

/// Whether the user hid a card of server `index`.
pub fn hidden(this: &Desktop, index: usize) -> bool {
    this.client
        .surfaces(index)
        .iter()
        .any(|entry| this.dismissed_surfaces.contains(&key(this, index, entry)))
}

/// A row of the integrations picker: the sender and what its card says.
pub(crate) fn describe(this: &Desktop, index: usize, entry: &ReceivedSurface) -> String {
    let who = this
        .client
        .servers
        .get(index)
        .and_then(|server| server.users.get(&entry.sender))
        .map_or_else(
            || "Integration".to_string(),
            |user| nuschl_core::text::clean_name(&user.name),
        );
    let title = entry.surface.nodes.iter().find_map(|node| match node {
        Node::Text {
            style: Style::Title,
            text,
        } => Some(text.as_str()),
        _ => None,
    });
    match title {
        Some(title) => format!("{who} · {title}"),
        None => who.to_owned(),
    }
}

/// One card: its header, its nodes after the title and subtitle, and a way to
/// hide it.
fn card(
    this: &Desktop,
    index: usize,
    entry: &nuschl_client::client::ReceivedSurface,
    dismiss_key: SurfaceKey,
    cx: &mut Context<Desktop>,
) -> AnyElement {
    let surface = &entry.surface;
    let card_id = format!("{}-{}", entry.sender, surface.id);
    let who = this
        .client
        .servers
        .get(index)
        .and_then(|server| server.users.get(&entry.sender))
        .map_or_else(
            || "Integration".to_string(),
            |user| nuschl_core::text::clean_name(&user.name),
        );
    let title = surface.nodes.iter().find_map(|node| match node {
        Node::Text {
            style: Style::Title,
            text,
        } => Some(text.as_str()),
        _ => None,
    });
    let subtitle = surface.nodes.iter().find_map(|node| match node {
        Node::Text {
            style: Style::Subtitle,
            text,
        } => Some(text.as_str()),
        _ => None,
    });
    let initial = title
        .or(Some(who.as_str()))
        .and_then(|text| text.chars().next())
        .unwrap_or('♪')
        .to_uppercase()
        .to_string();
    let mut rest = div().w_full().flex().flex_col().gap_2();
    for (position, node) in surface.nodes.iter().enumerate() {
        if matches!(
            node,
            Node::Text {
                style: Style::Title | Style::Subtitle,
                ..
            }
        ) {
            continue;
        }
        rest = rest.child(node_view(this, index, &card_id, entry, node, position, cx));
    }
    let header = div()
        .w_full()
        .flex()
        .items_start()
        .gap_2()
        .child(
            div()
                .flex_shrink_0()
                .size(px(40.))
                .rounded(px(8.))
                .flex()
                .items_center()
                .justify_center()
                .text_lg()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(color(TEXT))
                .bg(linear_gradient(
                    135.,
                    linear_color_stop(tint(ACCENT, 0xdd), 0.),
                    linear_color_stop(tint(ACCENT, 0x55), 1.),
                ))
                .child(initial),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_0p5()
                .child(
                    div()
                        .truncate()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(color(TEXT))
                        .child(layout::label(
                            format!("surface-title-{card_id}"),
                            title.unwrap_or(who.as_str()).to_owned(),
                        )),
                )
                .child(
                    div()
                        .truncate()
                        .text_xs()
                        .text_color(color(TEXT_MUTED))
                        .child(layout::label(
                            format!("surface-subtitle-{card_id}"),
                            subtitle.unwrap_or_default().to_owned(),
                        )),
                ),
        )
        .child({
            let key = dismiss_key.clone();
            crate::dialogs::icon_button(
                format!("surface-dismiss-{card_id}"),
                "window-close",
                "Hide card",
                TEXT_MUTED,
                None,
                move |this: &mut Desktop, _, cx: &mut Context<Desktop>| {
                    this.dismissed_surfaces.insert(key.clone());
                    cx.notify();
                },
                cx,
            )
        });
    div()
        .id(format!("surface-{card_id}"))
        .role(Role::Group)
        .aria_label(format!(
            "{who}: {}, {}",
            title.unwrap_or("integration card"),
            subtitle.unwrap_or("")
        ))
        .w_full()
        .flex_shrink_0()
        .p_2()
        .bg(color(SIDEBAR_FOOTER))
        .flex()
        .flex_col()
        .gap_2()
        .child(header)
        .child(rest)
        .into_any_element()
}

fn key(this: &Desktop, index: usize, entry: &ReceivedSurface) -> SurfaceKey {
    surface_key(&this.client.servers[index].id, entry)
}

fn node_view(
    this: &Desktop,
    index: usize,
    surface: &str,
    entry: &ReceivedSurface,
    node: &Node,
    position: usize,
    cx: &mut Context<Desktop>,
) -> AnyElement {
    match node {
        Node::Text { style, text } => {
            let line =
                div().w_full().min_w_0().truncate().child(
                    text!(text.clone()).with_id(format!("surface-text-{surface}-{position}")),
                );
            match style {
                Style::Title => line
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(color(TEXT))
                    .into_any_element(),
                Style::Subtitle | Style::Body => line
                    .text_xs()
                    .text_color(color(TEXT_MUTED))
                    .into_any_element(),
            }
        }
        Node::Volume => {
            // The sender asked for a volume control; the client draws its own
            // setting for that person. Nothing goes to the bot, and the bot
            // never learns the level.
            let user = this
                .client
                .servers
                .get(index)
                .and_then(|server| server.users.get(&entry.sender));
            let Some(user) = user else {
                return div().into_any_element();
            };
            let who = nuschl_client::native::UserKey::of(user);
            let (volume, _) = who.playback(&this.settings, &this.presences);
            let setting = match &who {
                nuschl_client::native::UserKey::Certificate(hash) => {
                    crate::slider::Setting::UserVolume(hash.clone())
                }
                nuschl_client::native::UserKey::Presence(instance) => {
                    crate::slider::Setting::PresenceVolume(*instance)
                }
            };
            let read_only = this.managed.contains(&setting.managed_key());
            let readout = setting.readout(volume);
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(crate::assets::icon("volume", 15., color(TEXT_MUTED)))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .text_xs()
                                .text_color(color(TEXT_MUTED))
                                .child(layout::label(
                                    format!("surface-volume-label-{surface}"),
                                    "Volume",
                                )),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(color(TEXT_MUTED))
                                .child(layout::label(format!("surface-volume-{surface}"), readout)),
                        ),
                )
                .child(crate::slider::slider(
                    crate::slider::Spec {
                        id: format!("surface-volume-slider-{surface}").into(),
                        name: "Volume".into(),
                        target: crate::slider::Target {
                            owner: crate::slider::Owner::Card,
                            setting,
                        },
                        value: volume,
                        read_only,
                    },
                    cx,
                ))
                .into_any_element()
        }
        Node::Progress {
            position_ms,
            duration_ms,
            advancing,
        } => {
            let elapsed = if *advancing {
                this.client.now_ms().saturating_sub(entry.received_ms)
            } else {
                0
            };
            let position = position_ms
                .saturating_add(elapsed)
                .min((*duration_ms).max(*position_ms));
            let fraction = if *duration_ms == 0 {
                0.
            } else {
                (position as f32 / *duration_ms as f32).clamp(0., 1.)
            };
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .id(format!("surface-progress-{surface}"))
                        .role(Role::ProgressIndicator)
                        .aria_label(format!("{} of {}", clock(position), clock(*duration_ms)))
                        .h(px(4.))
                        .w_full()
                        .rounded_full()
                        .bg(color(ELEVATED))
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(relative(fraction))
                                .rounded_full()
                                .bg(color(ACCENT)),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_xs()
                        .text_color(color(TEXT_MUTED))
                        .child(layout::label(
                            format!("surface-elapsed-{surface}"),
                            clock(position),
                        ))
                        .child(layout::label(
                            format!("surface-duration-{surface}"),
                            clock(*duration_ms),
                        )),
                )
                .into_any_element()
        }
        Node::Buttons(buttons) => {
            let mut row = div().flex().items_center().gap_1();
            let (sender, instance) = (entry.sender, entry.sender_instance);
            let (id, revision) = (entry.surface.id, entry.surface.revision);
            let mut trailing = Vec::new();
            for button in buttons {
                if button.icon == Icon::Headphones {
                    row = row.child(listen_toggle(this, index, surface, entry, button, cx));
                    continue;
                }
                let control = button.id;
                let button_id = format!("surface-button-{surface}-{control}");
                let label = button.label.clone();
                let press = move |this: &mut Desktop, _: &mut Window, cx: &mut Context<Desktop>| {
                    if this
                        .client
                        .press_surface(index, sender, instance, id, revision, control)
                        .is_ok()
                    {
                        cx.notify();
                    }
                };
                let icon = transport_icon(button.icon);
                let element = if !button.enabled {
                    dimmed(button_id, icon, label)
                } else if let Some(icon) = icon {
                    let background = match button.icon {
                        Icon::Play | Icon::Pause => ACCENT,
                        _ => ELEVATED,
                    };
                    crate::dialogs::icon_button(
                        button_id,
                        icon,
                        label,
                        TEXT,
                        Some(background),
                        press,
                        cx,
                    )
                } else {
                    crate::dialogs::styled_button(
                        button_id,
                        label,
                        crate::dialogs::Tone::Secondary,
                        press,
                        cx,
                    )
                };
                if button.icon == Icon::Web {
                    trailing.push(element);
                } else {
                    row = row.child(element);
                }
            }
            if !trailing.is_empty() {
                row = row.child(div().flex_1());
                for control in trailing {
                    row = row.child(control);
                }
            }
            row.into_any_element()
        }
    }
}

/// Listening to the channel the card's sender speaks in: on when the user is in
/// it or already listening, otherwise one press away when the server allows it.
fn listen_toggle(
    this: &Desktop,
    index: usize,
    surface: &str,
    entry: &ReceivedSurface,
    button: &Button,
    cx: &mut Context<Desktop>,
) -> AnyElement {
    let Some(server) = this.client.servers.get(index) else {
        return div().into_any_element();
    };
    let Some(channel) = server.users.get(&entry.sender).map(|user| user.channel) else {
        return div().into_any_element();
    };
    let own = server
        .own_session
        .and_then(|session| server.users.get(&session));
    let here = own.is_some_and(|own| own.channel == channel);
    let listening = here || own.is_some_and(|own| own.listening.contains(&channel));
    // The server drops a listen into a channel the client does not see, so the
    // control follows the same visibility it does.
    let seen = here || server.seen_channels.contains(&channel);
    let allowed = seen && (here || server.may_try(channel, perm::LISTEN));
    if !button.enabled || (!allowed && !listening) {
        // Drawn, dimmed and unpressed: the server would refuse the listen.
        return dimmed(
            format!("surface-listen-{surface}"),
            Some("headphones-off"),
            button.label.clone(),
        );
    }
    crate::dialogs::icon_button(
        format!("surface-listen-{surface}"),
        if listening {
            "headphones"
        } else {
            "headphones-off"
        },
        button.label.clone(),
        if listening { TEXT } else { TEXT_MUTED },
        listening.then_some(ACCENT),
        move |this, _, cx| {
            if here {
                return;
            }
            this.run(
                index,
                Command::Listen {
                    channel,
                    listen: !listening,
                },
            );
            cx.notify();
        },
        cx,
    )
}

/// The compiled asset of a transport control. `None` and `Headphones` have
/// their own drawing and no name here.
fn transport_icon(icon: Icon) -> Option<&'static str> {
    match icon {
        Icon::Play => Some("play"),
        Icon::Pause => Some("pause"),
        Icon::Next => Some("next"),
        Icon::Previous => Some("previous"),
        Icon::Web => Some("web"),
        Icon::None | Icon::Headphones => None,
    }
}

/// A control the client draws and takes no press for: the bot disabled it, or
/// the server would refuse the action. With an icon it is a 32px square; with a
/// label alone it widens to the text.
fn dimmed(id: String, icon: Option<&'static str>, label: String) -> AnyElement {
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label.clone())
        .flex_shrink_0()
        .h(px(32.))
        .when(icon.is_some(), |control| control.w(px(32.)))
        .when(icon.is_none(), |control| control.px(px(10.)))
        .rounded(px(6.))
        .flex()
        .items_center()
        .justify_center()
        .bg(tint(ELEVATED, 0x2e))
        .opacity(0.45)
        .child(match icon {
            Some(icon) => crate::assets::icon(icon, 18., color(TEXT_MUTED)).into_any_element(),
            None => div()
                .text_xs()
                .text_color(color(TEXT_MUTED))
                .child(label)
                .into_any_element(),
        })
        .into_any_element()
}

fn clock(ms: u64) -> String {
    let seconds = ms / 1000;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

#[cfg(test)]
mod tests {
    use super::{Node, ReceivedSurface, surface_key};
    use nuschl_core::integration::Surface;

    #[test]
    fn dismissals_follow_accounts_and_distinguish_guest_presences() {
        let mut card = ReceivedSurface {
            sender: 1,
            sender_instance: 10,
            sender_user_id: Some(0),
            surface: Surface {
                id: 1,
                revision: 1,
                nodes: vec![Node::Volume],
            },
            received_ms: 0,
        };
        let account = surface_key("server", &card);
        card.sender = 2;
        card.sender_instance = 20;
        card.surface.revision += 1;
        assert_eq!(account, surface_key("server", &card));
        assert_ne!(account, surface_key("other", &card));
        card.sender_user_id = None;
        let guest = surface_key("server", &card);
        assert_ne!(account, guest);
        card.sender_instance += 1;
        assert_ne!(guest, surface_key("server", &card));
    }
}
