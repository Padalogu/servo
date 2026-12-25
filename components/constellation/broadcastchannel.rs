/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::HashMap;

use log::{debug, warn};
use rustc_hash::FxHashMap;
use servo_base::generic_channel::GenericCallback;
use servo_base::id::{BroadcastChannelRouterId, PipelineId};
use servo_constellation_traits::BroadcastChannelMsg;
use servo_url::ImmutableOrigin;

#[derive(Default)]
pub(crate) struct BroadcastChannels {
    /// A map of broadcast routers to their Generic sender.
    routers: FxHashMap<BroadcastChannelRouterId, GenericCallback<BroadcastChannelMsg>>,

    /// Owning `(PipelineId, is_private, container_id, ImmutableOrigin)` for each registered router,
    /// used to authorize teardown messages that race with pipeline exit, enforce partition
    /// isolation, and clean up routers when a pipeline or content process exits abruptly.
    router_owners:
        FxHashMap<BroadcastChannelRouterId, (PipelineId, bool, Option<String>, ImmutableOrigin)>,

    /// A map of `(is_private, container_id, origin)` to a map of channel name to a list of
    /// relevant routers. Partitioning by `(is_private, container_id)` ensures BroadcastChannel
    /// messages never cross between public, private, or distinct container sessions.
    channels: HashMap<
        (bool, Option<String>, ImmutableOrigin),
        HashMap<String, Vec<BroadcastChannelRouterId>>,
    >,
}

impl BroadcastChannels {
    /// Add a new broadcast router owned by `pipeline_id`, `(is_private, container_id)`, and `origin`.
    #[servo_tracing::instrument(skip_all)]
    pub fn new_broadcast_channel_router(
        &mut self,
        router_id: BroadcastChannelRouterId,
        broadcast_callback: GenericCallback<BroadcastChannelMsg>,
        pipeline_id: PipelineId,
        is_private: bool,
        container_id: Option<String>,
        origin: ImmutableOrigin,
    ) {
        if self.routers.insert(router_id, broadcast_callback).is_some() {
            warn!("Multiple attempts to add BroadcastChannel router.");
        }
        let container_id = if is_private { None } else { container_id };
        self.router_owners
            .insert(router_id, (pipeline_id, is_private, container_id, origin));
    }

    /// Returns `true` if `router_id` is currently owned by `(pipeline_id, origin)`.
    pub fn is_router_owned_by(
        &self,
        router_id: &BroadcastChannelRouterId,
        pipeline_id: PipelineId,
        origin: &ImmutableOrigin,
    ) -> bool {
        self.router_owners
            .get(router_id)
            .is_some_and(|(owner_pipeline, _, _, owner_origin)| {
                *owner_pipeline == pipeline_id && owner_origin == origin
            })
    }

    /// Returns the `(is_private, container_id)` partition recorded for `router_id`, if registered.
    pub fn router_partition(&self, router_id: &BroadcastChannelRouterId) -> Option<(bool, Option<String>)> {
        self.router_owners
            .get(router_id)
            .map(|(_, is_private, container_id, _)| (*is_private, container_id.clone()))
    }

    /// Returns `true` if `router_id` is currently registered.
    pub fn has_router(&self, router_id: &BroadcastChannelRouterId) -> bool {
        self.routers.contains_key(router_id)
    }

    /// Remove a broadcast router.
    #[servo_tracing::instrument(skip_all)]
    pub fn remove_broadcast_channel_router(&mut self, router_id: BroadcastChannelRouterId) {
        self.router_owners.remove(&router_id);
        if self.routers.remove(&router_id).is_none() {
            debug!("BroadcastChannel router {router_id:?} was already removed.");
            return;
        }
        // Also remove the router_id from the broadcast_channels list and prune empty maps.
        self.channels.retain(|_, channels| {
            channels.retain(|_, routers| {
                routers.retain(|router| router != &router_id);
                !routers.is_empty()
            });
            !channels.is_empty()
        });
    }

    /// Remove all broadcast routers owned by a pipeline that has exited or crashed.
    #[servo_tracing::instrument(skip_all)]
    pub fn remove_routers_for_pipeline(&mut self, pipeline_id: PipelineId) {
        let router_ids: Vec<BroadcastChannelRouterId> = self
            .router_owners
            .iter()
            .filter_map(|(router_id, (owner_pipeline, _, _, _))| {
                (*owner_pipeline == pipeline_id).then_some(*router_id)
            })
            .collect();
        for router_id in router_ids {
            self.remove_broadcast_channel_router(router_id);
        }
    }

    /// Note a new channel-name relevant to a given broadcast router.
    #[servo_tracing::instrument(skip_all)]
    pub fn new_broadcast_channel_name_in_router(
        &mut self,
        router_id: BroadcastChannelRouterId,
        channel_name: String,
        is_private: bool,
        container_id: Option<String>,
        origin: ImmutableOrigin,
    ) {
        let container_id = if is_private { None } else { container_id };
        let channels = self
            .channels
            .entry((is_private, container_id, origin))
            .or_default();
        let routers = channels.entry(channel_name).or_default();
        if !routers.contains(&router_id) {
            routers.push(router_id);
        }
    }

    /// Remove a channel-name for a given broadcast router.
    #[servo_tracing::instrument(skip_all)]
    pub fn remove_broadcast_channel_name_in_router(
        &mut self,
        router_id: BroadcastChannelRouterId,
        channel_name: String,
        is_private: bool,
        container_id: Option<String>,
        origin: ImmutableOrigin,
    ) {
        let container_id = if is_private { None } else { container_id };
        let key = (is_private, container_id, origin);
        let remove_origin = if let Some(channels) = self.channels.get_mut(&key) {
            let is_empty = if let Some(routers) = channels.get_mut(&channel_name) {
                routers.retain(|router| router != &router_id);
                routers.is_empty()
            } else {
                debug!(
                    "BroadcastChannel {:?} at {:?} already removed for router {:?}",
                    channel_name, key.2, router_id
                );
                return;
            };
            if is_empty {
                channels.remove(&channel_name);
            }
            channels.is_empty()
        } else {
            debug!(
                "Attempt to remove a channel name for an origin without channels {:?}",
                key.2
            );
            false
        };
        if remove_origin {
            self.channels.remove(&key);
        }
    }

    /// Broadcast a message via routers in various event-loops within the same
    /// `(is_private, container_id, origin)` partition.
    #[servo_tracing::instrument(skip_all)]
    pub fn schedule_broadcast(
        &self,
        router_id: BroadcastChannelRouterId,
        is_private: bool,
        container_id: Option<String>,
        message: BroadcastChannelMsg,
    ) {
        let container_id = if is_private { None } else { container_id };
        let key = (is_private, container_id, message.origin.clone());
        if let Some(channels) = self.channels.get(&key) {
            let routers = match channels.get(&message.channel_name) {
                Some(routers) => routers,
                None => return debug!("Broadcast to channel name without active routers."),
            };
            for router in routers {
                // Exclude the sender of the broadcast.
                // Broadcasting locally is done at the point of sending.
                if router == &router_id {
                    continue;
                }

                if let Some(broadcast_ipc_sender) = self.routers.get(router) {
                    if broadcast_ipc_sender.send(message.clone()).is_err() {
                        debug!("Failed to broadcast message to closed router: {:?}", router);
                    }
                } else {
                    debug!("No sender for broadcast router: {:?}", router);
                }
            }
        } else {
            debug!(
                "Attempt to schedule a broadcast for an origin without routers {:?}",
                message.origin
            );
        }
    }
}
