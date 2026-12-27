//! Peer-message inbox gating, queueing caps, and mid-turn notices.

use std::collections::VecDeque;

use crate::agent::Event;
use crate::external::wire::{self, IncomingRequest, UserLine};
use crate::ids::PromptId;
use crate::settings::PeerMessages;

use super::turns::{Queued, SteerSource};
use super::{Adapter, Effect};
use crate::acp::outbox::{bound_envelope, unwrapped};

/// Maximum unapproved peer messages held awaiting user decision at one time.
pub(super) const MAX_WAITING_PEERS: usize = 32;
/// Maximum approved peer messages held in the prompt queue at one time.
pub(super) const MAX_QUEUED_PEERS: usize = 32;
/// Maximum total envelope bytes coalesced into a single peer turn or `check_messages` batch.
pub(super) const MAX_COALESCED_PEER_BYTES: usize = 256 * 1024;

/// A peer message waiting for your approval, bound to its OS-verified sender identity.
#[derive(Debug, Clone)]
pub(super) struct WaitingPeer {
    verified_sender: Option<String>,
    content: String,
}

impl Adapter {
    /// Allows future messages from a verified `sender` (such as a parent or spawned worker
    /// session) to come in without asking.
    pub(in crate::acp) fn let_sender_in(&mut self, sender: String) {
        self.senders_let_in.insert(sender);
    }

    /// Takes another session's message from the inbox. It comes in if `verified_sender` was let
    /// in, or `peer_messages` lets all in; otherwise it waits while the window asks.
    pub(in crate::acp) fn peer(
        &mut self,
        content: String,
        verified_sender: Option<&str>,
        peer_messages: PeerMessages,
    ) -> Vec<Effect> {
        let (claimed, body) = unwrapped(&content);
        let let_in = match peer_messages {
            PeerMessages::LetAllIn => true,
            PeerMessages::AskEachSender => {
                verified_sender.is_some_and(|name| self.senders_let_in.contains(name))
            }
        };
        if let_in {
            return self.came_in(verified_sender, &content);
        }
        if self.waiting.len() >= MAX_WAITING_PEERS {
            tracing::warn!(
                limit = MAX_WAITING_PEERS,
                "too many unapproved peer messages waiting: dropped"
            );
            return Vec::new();
        }
        // Only a sender verified by its running session record can be remembered for later; an
        // unverified sender is asked every time.
        let shown_sender = verified_sender.or(claimed.as_deref());
        let request = match IncomingRequest::incoming_message(verified_sender, body) {
            Ok(mut request) => {
                if verified_sender.is_none()
                    && let Some(claimed) = shown_sender
                    && let IncomingRequest::CanUseTool { input, .. } = &mut request
                    && let Ok(mut parsed) = serde_json::from_value::<
                        crate::external::tool_input::IncomingMessageInput,
                    >(input.clone())
                {
                    parsed.from = format!("{claimed} (unverified)");
                    if let Ok(updated) = serde_json::to_value(parsed) {
                        *input = updated;
                    }
                }
                request
            }
            Err(error) => {
                tracing::warn!(%error, "a message waiting to come in can't be asked about: turned down");
                return Vec::new();
            }
        };
        let request_id = self.local_request(crate::ids::RequestKind::AcpMessage);
        self.waiting.insert(
            request_id.clone(),
            WaitingPeer {
                verified_sender: verified_sender.map(str::to_owned),
                content,
            },
        );
        vec![Effect::ToWindow(Event::ControlRequest {
            request_id,
            request,
        })]
    }

    /// Lets in a message you allowed, and its verified sender if you took that offer.
    pub(super) fn let_in(
        &mut self,
        waiting: &WaitingPeer,
        offered: &[wire::PermissionUpdate],
    ) -> Vec<Effect> {
        if let Some(verified) = waiting.verified_sender.as_deref()
            && wire::sender_let_in(offered).as_deref() == Some(verified)
        {
            self.senders_let_in.insert(verified.to_owned());
        }
        self.came_in(waiting.verified_sender.as_deref(), &waiting.content)
    }

    /// Shows another session's message and delivers it (steering mid-turn when supported, or
    /// queuing otherwise), rebuilding the envelope from `verified_sender` so unauthenticated
    /// sender attributes cannot drift.
    fn came_in(&mut self, verified_sender: Option<&str>, content: &str) -> Vec<Effect> {
        let (claimed, body) = unwrapped(content);
        let (name, envelope) = bound_envelope(verified_sender, claimed.as_deref(), &body);
        let id = PromptId::new_random();
        let mut effects = vec![Effect::ToWindow(Event::User(UserLine::from_peer(
            envelope.clone(),
            name,
            Some(body),
            Some(id),
        )))];
        if self.queued_peer_count() >= MAX_QUEUED_PEERS {
            tracing::warn!(
                limit = MAX_QUEUED_PEERS,
                "too many peer messages queued: marked cancelled"
            );
            effects.push(Effect::ToWindow(Event::CommandLifecycle {
                prompt: id,
                state: wire::CommandState::Cancelled,
            }));
            return effects;
        }
        let queued = Queued::Peer { id, envelope };
        if self.can_steer_now() && self.queue.is_empty() {
            effects.extend(self.steer_batch(vec![queued], SteerSource::Fresh));
        } else {
            self.queue.push_back(queued);
            if self.is_busy() || self.acp_session().is_none() {
                effects.push(Effect::ToWindow(Event::CommandLifecycle {
                    prompt: id,
                    state: wire::CommandState::Queued,
                }));
            } else {
                effects.extend(self.next_turn());
            }
        }
        effects
    }

    /// Returns how many approved peer messages are currently waiting in `self.queue`.
    pub(super) fn queued_peer_count(&self) -> usize {
        self.queue
            .iter()
            .filter(|queued| matches!(queued, Queued::Peer { .. }))
            .count()
    }

    /// Removes and returns queued peer messages in arrival order (up to
    /// [`MAX_COALESCED_PEER_BYTES`], always at least one if present) while keeping queued user
    /// prompts untouched.
    pub(super) fn drain_queued_peers(&mut self) -> (Vec<PromptId>, Vec<String>) {
        let mut ids = Vec::new();
        let mut envelopes = Vec::new();
        let mut bytes = 0_usize;
        let mut capped = false;
        let mut kept = VecDeque::with_capacity(self.queue.len());
        for queued in std::mem::take(&mut self.queue) {
            match queued {
                Queued::Peer { id, envelope } if !capped => {
                    let next_bytes = if envelopes.is_empty() {
                        envelope.len()
                    } else {
                        bytes.saturating_add(envelope.len()).saturating_add(2)
                    };
                    if !envelopes.is_empty() && next_bytes > MAX_COALESCED_PEER_BYTES {
                        capped = true;
                        kept.push_back(Queued::Peer { id, envelope });
                    } else {
                        bytes = next_bytes;
                        ids.push(id);
                        envelopes.push(envelope);
                    }
                }
                other @ (Queued::User { .. } | Queued::Peer { .. }) => kept.push_back(other),
            }
        }
        self.queue = kept;
        (ids, envelopes)
    }

    /// Appends a trusted count notice to a Warte MCP tool answer (`send_message`,
    /// `list_sessions`, `start_session`) when approved peer messages are queued, keeping raw
    /// untrusted peer content isolated to `check_messages` and peer turns.
    pub(in crate::acp) fn note_pending_peers(&self, answer: &mut crate::acp::tool::Answer) {
        let count = self.queued_peer_count();
        if count == 0 {
            return;
        }
        if count == 1 {
            answer.text.push_str(
                "\n\nNote: 1 incoming message is waiting; call check_messages to read it.",
            );
        } else {
            answer.text.push_str("\n\nNote: ");
            answer.text.push_str(&count.to_string());
            answer
                .text
                .push_str(" incoming messages are waiting; call check_messages to read them.");
        }
    }
}
