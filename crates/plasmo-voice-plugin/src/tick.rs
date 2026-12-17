//! The Pumpkin event bridge: how the voice data plane gets its turn to run.
//!
//! The nonblocking UDP socket is polled on each [`ServerTickStartEvent`]. Host
//! permission checks and custom payload sends can suspend the callback, so the
//! runtime lock is only held for synchronous reads and updates.

use pumpkin_plugin_api::Server;
use pumpkin_plugin_api::events::{EventHandler, EventPriority, EventRef, ServerTickStartEvent};
use pumpkin_plugin_api::text::TextComponent;

use crate::channel::{self, wit_uuid};
use crate::commands::broadcast_player_info;
use crate::config::ALLOW_FREECAM;
use crate::mute;
use crate::runtime::with_runtime;
use uuid::Uuid;

/// How often the vanish table is re-read from the host, in server ticks.
///
/// 20 ticks ≈ 1 s at the default 20 Hz, which is fine for a visibility mirror:
/// the host's `hidePlayer`/`showPlayer` calls take effect on the next sync.
const VISIBILITY_SYNC_TICKS: i32 = 20;

/// How often every connected voice player's permissions are re-read from the host, in
/// server ticks.
///
/// Upstream re-sends `ConfigPlayerInfoPacket` on a permission-change *event*
/// (`onPermissionUpdate`); Pumpkin API 0.2 has no such event, so the pump polls
/// `has_permission` on the same cadence as the visibility mirror (~1 s at 20 Hz).
/// The cost is one host round-trip per connected player per sweep — the same shape
/// as [`sync_visibility`] — and a changed value simply produces one more
/// `ConfigPlayerInfo` datagram than upstream would. Freecam (the only permission
/// this server synchronises) changes rarely, so in practice the sweep is silent.
const PERMISSION_SYNC_TICKS: i32 = VISIBILITY_SYNC_TICKS;

/// How often every voice player's live position is re-read from the host, in
/// server ticks.
///
/// 1 tick ≈ 50 ms at the default 20 Hz, i.e. every tick: the relay should be
/// able to trust the position table the way upstream trusts a live world read
/// at relay time. The move event below is a sub-tick hint between syncs, not
/// the source of truth — a player who joins and stands still, or who is moved
/// by something that never fires a `PlayerMoveEvent`, still gets a position.
const POSITION_SYNC_TICKS: i32 = 1;

/// One live position read from the host: the player, the world they are in, and
/// their coordinates. The world is `None` only between registration and the
/// first successful read.
type LivePosition = (Uuid, Option<String>, (f64, f64, f64));

/// How often temporary mutes are re-checked, in server ticks.
///
/// 100 ticks ≈ 5 s at the default 20 Hz, mirroring upstream `VoiceMuteManager`'s
/// `scheduleAtFixedRate(..., 5, TimeUnit.SECONDS)` sweep. The store is also
/// consulted per packet (`mute::is_muted`), so this sweep only announces the
/// lift and tidies the table — nothing is enforced here.
const MUTE_SWEEP_TICKS: i32 = 100;

/// Cheap, zero-sized handle handed to the host as an event handler.
///
/// It carries no state: the data plane it pumps is the process-global runtime.
pub struct TickPump;

impl EventHandler<ServerTickStartEvent> for TickPump {
    /// Drains a bounded batch of datagrams and sends the resulting control messages.
    async fn handle(&self, server: Server, event: EventRef<'_, ServerTickStartEvent>) {
        let Ok(event) = event.get() else { return };
        // Re-read every voice player's live position from the host, so the relay
        // never depends on move events arriving (upstream reads the world at
        // relay time; the scheduled sync is the guest's way to the same truth).
        if event.tick % POSITION_SYNC_TICKS == 0 {
            sync_positions(&server);
        }
        // Re-mirror the host's vanish table a few times a second. Doing it here,
        // before the pump, means this tick's relay already uses fresh visibility.
        if event.tick % VISIBILITY_SYNC_TICKS == 0 {
            sync_visibility(&server);
        }
        // Re-read each connected player's permissions on the same cadence, re-sending
        // ConfigPlayerInfo when a value changed (upstream's onPermissionUpdate, reached
        // by polling because Pumpkin has no permission-change event).
        if event.tick % PERMISSION_SYNC_TICKS == 0 {
            sync_permissions(&server).await;
        }
        // Lift expired temporary mutes on the same schedule as upstream
        // (`VoiceMuteManager.tick()` every 5 s). The pump then flushes the
        // PlayerInfoUpdate broadcasts below, like a `/vunmute` would.
        if event.tick % MUTE_SWEEP_TICKS == 0 {
            expire_mutes(&server);
        }
        let (received, sent) = with_runtime(|runtime| runtime.pump());
        // The socket and the channel cannot be driven from the same borrow, so the pump
        // queues control messages and they are written out here — inside the same tick,
        // so a client that connects is told about it before the next one.
        channel::flush(&server).await;
        if received > 0 {
            tracing::trace!(tick = event.tick, received, sent, "voice tick");
        }
    }
}

/// Re-reads the host's per-player `has_permission` and re-sends `ConfigPlayerInfo`
/// to any player whose snapshot changed.
///
/// Upstream announces permissions by event (`onPermissionUpdate`); Pumpkin API 0.2
/// exposes no permission-change event, so this sweep is the guest's way to the
/// same truth — a poll on the same cadence as [`sync_visibility`]. The host owns
/// the permission values (its `has-permission` state); the guest can only observe
/// them one round-trip at a time, so the ids are snapshotted inside the lock and
/// each host query happens outside it, like the visibility sweep. A player with
/// no snapshot yet (just connected, `None`) counts as changed, so the *real*
/// value reaches the client even when registration guessed the default `true`.
async fn sync_permissions(server: &Server) {
    // All registered players, not just UDP-connected ones: upstream's
    // `onPermissionUpdate` addresses any online player (`player.sendPacket`),
    // so a listener who has not opened a voice connection yet still gets the
    // corrected config ahead of their first `ConfigPlayerInfo`-free burst.
    let ids = with_runtime(|runtime| {
        runtime
            .protocol()
            .map_or_else(Vec::new, |protocol| protocol.registered_player_ids())
    });
    for player_id in ids {
        let Some(player) = server.get_player_by_uuid(wit_uuid(player_id)) else {
            continue;
        };
        let permissions = vec![(
            ALLOW_FREECAM.to_string(),
            player.has_permission(ALLOW_FREECAM.into()).await,
        )];
        with_runtime(|runtime| {
            let packets = {
                let Some(protocol) = runtime.protocol_mut() else {
                    return;
                };
                // A leave callback can unregister this player during the lookup.
                if protocol.registered_player(&player_id).is_none()
                    || protocol.announced_permissions(&player_id) == Some(&permissions)
                {
                    return;
                }
                protocol.set_announced_permissions(player_id, permissions.clone());
                protocol.control().permission_update(player_id, permissions)
            };
            for packet in packets {
                runtime.push_control(packet);
            }
        });
    }
}

/// Re-reads the host's per-player `canSee` and pushes the result into the server.
///
/// The host owns the vanish truth (its `hidePlayer`/`showPlayer` state); the
/// guest can only observe it through `canSee`. Rebuilding the whole table every
/// sync keeps it free of stale entries for players who left between syncs, at
/// the cost of an O(n²) `canSee` sweep over registered players — cheap at the
/// player counts a 20 Hz schedule implies.
fn sync_visibility(server: &Server) {
    use std::collections::HashSet;

    // Snapshot the ids inside the lock (cheap), then query the host outside it
    // (each `can_see` is a host round-trip), then write the table back.
    let ids = with_runtime(|runtime| {
        runtime
            .protocol()
            .map_or_else(Vec::new, |protocol| protocol.registered_player_ids())
    });
    if ids.len() < 2 {
        return;
    }

    let mut hidden = HashSet::new();
    for (i, &viewer) in ids.iter().enumerate() {
        for &target in &ids[i + 1..] {
            // The generated resource methods take `other` by value (the handle
            // is consumed), so fetch a fresh handle per direction.
            let viewer_sees_target =
                server
                    .get_player_by_uuid(wit_uuid(viewer))
                    .is_some_and(|viewer_player| {
                        server
                            .get_player_by_uuid(wit_uuid(target))
                            .is_some_and(|target_player| viewer_player.can_see(target_player))
                    });
            if !viewer_sees_target {
                hidden.insert((viewer, target));
            }

            let target_sees_viewer =
                server
                    .get_player_by_uuid(wit_uuid(target))
                    .is_some_and(|target_player| {
                        server
                            .get_player_by_uuid(wit_uuid(viewer))
                            .is_some_and(|viewer_player| target_player.can_see(viewer_player))
                    });
            if !target_sees_viewer {
                hidden.insert((target, viewer));
            }
        }
    }

    with_runtime(|runtime| {
        if let Some(protocol) = runtime.protocol_mut() {
            protocol.set_hidden_players(hidden);
        }
    });
}

/// Re-reads every registered voice player's live position from the host.
///
/// Upstream computes a listener set by reading the world at relay time; a guest
/// cannot reach the world directly, so this pushes the host's live positions in
/// on a schedule. The `PlayerMoveEvent` handler in [`crate::channel`] is kept as
/// a sub-tick hint, but it can miss players who never fire a move event (a
/// freshly joined standing player, an external `/tp`), which is exactly what the
/// per-tick sync catches. Skipping a player (offline or not yet registered)
/// leaves their last known position in place, like a stale cache entry.
fn sync_positions(server: &Server) {
    // Snapshot the ids inside the lock (cheap), then query the host outside it
    // (each `get_position` is a host round-trip), like `sync_visibility` does.
    let ids = with_runtime(|runtime| {
        runtime
            .protocol()
            .map_or_else(Vec::new, |protocol| protocol.registered_player_ids())
    });

    let mut fresh: Vec<LivePosition> = Vec::with_capacity(ids.len());
    for id in ids {
        let Some(player) = server.get_player_by_uuid(wit_uuid(id)) else {
            continue;
        };
        fresh.push((id, Some(player.get_world().get_id()), player.get_position()));
    }

    with_runtime(|runtime| {
        if let Some(protocol) = runtime.protocol_mut() {
            for (player_id, world, position) in fresh {
                protocol.set_position(&player_id, world, position);
            }
        }
    });
}

/// Lifts every expired temporary mute, mirroring upstream `VoiceMuteManager.tick()`:
///
/// 1. the store record is removed (`expire_due`), exactly like an `unmute`;
/// 2. the voice clients hear about the change through a `PlayerInfoUpdate`;
/// 3. the player is told `"You've been unmuted"` — unless `notify.unmuted` is off,
///    upstream's `silent = ... || !notifications().unmuted()` gate.
///
/// Mute *enforcement* never relied on this sweep (packets are checked against
/// `mute::is_muted` per datagram), so a delayed sweep only delays the notice.
fn expire_mutes(server: &Server) {
    let freed = mute::expire_due(crate::server::now_ms());
    if freed.is_empty() {
        return;
    }
    for player_id in &freed {
        broadcast_player_info(player_id);
    }
    let notify = with_runtime(|runtime| {
        runtime
            .protocol()
            .is_some_and(|protocol| protocol.config().notify_unmuted())
    });
    if !notify {
        return;
    }
    let notice = mute::unmuted_notice();
    for player_id in freed {
        if let Some(player) = server.get_player_by_uuid(wit_uuid(player_id)) {
            player.send_system_message(TextComponent::text(&notice), false);
        }
    }
}

/// Observes the tick without modifying the event.
pub fn register(context: &pumpkin_plugin_api::Context) -> u32 {
    context.register_event_handler(TickPump, EventPriority::Normal, false)
}
