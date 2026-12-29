//! Hosted-room service worker cycle, driver-lease keeper and publication writer.
//!
//! Bounded port of the transport-free coordinator in upstream
//! `tui_gateway/hosted_room_driver.py` + `tui_gateway/hosted_room_lease_keeper.py`: the lease
//! keeper renews a live driver lease at a bounded interval and reports a lost lease; the service
//! cycle acquires/renews one lease per locally-owned live room, recovers abandoned attempts once
//! per cycle, and publishes planned terminal effects idempotently into the room log.

use std::path::{Path, PathBuf};

use hermes_sqlite::{
    DriverLease, DriverRecovery, HostedRoomEvent, HostedRoomRecord, acquire_driver_lease,
    append_hosted_room_event, list_driver_tasks, list_hosted_rooms, recover_driver_tasks,
    renew_driver_lease,
};
use serde_json::Value;

use crate::groups_discussion::{DiscussionTaskPlan, PublicationPlan, plan_publication};

/// Renews one exact driver lease while a turn waits for a profile lock and runs.
#[derive(Clone, Debug)]
pub struct LeaseKeeper {
    lease: DriverLease,
    interval_seconds: f64,
    last_renewed_at: f64,
    lost: Option<String>,
}

impl LeaseKeeper {
    pub fn new(lease: DriverLease, interval_seconds: f64, now: f64) -> Result<Self, String> {
        if !interval_seconds.is_finite() || interval_seconds <= 0.0 || !now.is_finite() {
            return Err("lease keeper interval must be a finite positive number".to_owned());
        }
        Ok(Self {
            lease,
            interval_seconds,
            last_renewed_at: now,
            lost: None,
        })
    }

    pub fn lease(&self) -> &DriverLease {
        &self.lease
    }

    pub fn lost(&self) -> Option<&str> {
        self.lost.as_deref()
    }

    pub fn is_lost(&self) -> bool {
        self.lost.is_some()
    }

    /// Renew on the caller's thread, fencing it if the lease was lost while waiting.
    pub fn renew_now(
        &mut self,
        profile_root: &Path,
        ttl_seconds: f64,
        now: f64,
    ) -> Result<DriverLease, String> {
        if let Some(lost) = &self.lost {
            return Err(lost.clone());
        }
        match renew_driver_lease(profile_root, &self.lease, ttl_seconds, now) {
            Ok(renewed) => {
                self.lease = renewed.clone();
                self.last_renewed_at = now;
                Ok(renewed)
            }
            Err(error) => {
                self.lost = Some(error.clone());
                Err(error)
            }
        }
    }

    /// Periodic tick: renew only once `interval_seconds` elapsed since the last renewal.
    pub fn tick(
        &mut self,
        profile_root: &Path,
        ttl_seconds: f64,
        now: f64,
    ) -> Result<Option<DriverLease>, String> {
        if self.is_lost() {
            return Err(self.lost.clone().unwrap_or_default());
        }
        if !now.is_finite() || now - self.last_renewed_at < self.interval_seconds {
            return Ok(None);
        }
        self.renew_now(profile_root, ttl_seconds, now).map(Some)
    }
}

/// One room's state after a service cycle.
#[derive(Clone, Debug, PartialEq)]
pub struct RoomCycle {
    pub room_id: String,
    pub authority_epoch: i64,
    pub lease: Option<DriverLease>,
    pub recovery: Option<DriverRecovery>,
    pub queued_tasks: usize,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ServiceCycle {
    pub rooms: Vec<RoomCycle>,
}

impl ServiceCycle {
    pub fn leased_rooms(&self) -> usize {
        self.rooms
            .iter()
            .filter(|room| room.lease.is_some())
            .count()
    }

    pub fn blocked_rooms(&self) -> usize {
        self.rooms
            .iter()
            .filter(|room| {
                room.recovery
                    .as_ref()
                    .is_some_and(|recovery| !recovery.indeterminate.is_empty())
            })
            .count()
    }
}

/// Same-gateway hosted-room service worker (transport-free).
#[derive(Clone, Debug)]
pub struct HostedRoomService {
    pub profile_root: PathBuf,
    pub gateway_id: String,
    pub process_generation: String,
    pub lease_ttl_seconds: f64,
    pub local_profiles: Vec<String>,
}

impl HostedRoomService {
    pub fn new(
        profile_root: impl Into<PathBuf>,
        gateway_id: impl Into<String>,
        process_generation: impl Into<String>,
        lease_ttl_seconds: f64,
        local_profiles: Vec<String>,
    ) -> Self {
        Self {
            profile_root: profile_root.into(),
            gateway_id: gateway_id.into(),
            process_generation: process_generation.into(),
            lease_ttl_seconds,
            local_profiles,
        }
    }

    /// Run one bounded cycle over locally-owned live rooms: acquire/renew a driver lease and
    /// recover abandoned work. A room held by another live generation is reported skipped.
    pub fn service_cycle(&self, now: f64) -> Result<ServiceCycle, String> {
        let rooms = list_hosted_rooms(&self.profile_root, false, 500, 0)?;
        let mut cycle = ServiceCycle::default();
        for room in rooms
            .into_iter()
            .filter(|room| room.authority_gateway_id == self.gateway_id)
        {
            let lease = acquire_driver_lease(
                &self.profile_root,
                &room.room_id,
                &self.gateway_id,
                room.authority_epoch,
                &self.process_generation,
                self.lease_ttl_seconds,
                now,
            );
            let room_id = room.room_id.clone();
            let lease = match lease {
                Ok(lease) => lease,
                Err(error) => {
                    cycle.rooms.push(RoomCycle {
                        room_id: room_id.clone(),
                        authority_epoch: room.authority_epoch,
                        lease: None,
                        recovery: None,
                        queued_tasks: list_driver_tasks(&self.profile_root, &room_id, None)
                            .map(|tasks| {
                                tasks
                                    .iter()
                                    .filter(|task| task["status"] == "queued")
                                    .count()
                            })
                            .unwrap_or(0),
                        error: Some(error),
                    });
                    continue;
                }
            };
            let recovery = recover_driver_tasks(&self.profile_root, &lease, now);
            let (recovery, error) = match recovery {
                Ok(recovery) => (Some(recovery), None),
                Err(error) => (None, Some(error)),
            };
            let queued_tasks = list_driver_tasks(&self.profile_root, &room_id, None)
                .map(|tasks| {
                    tasks
                        .iter()
                        .filter(|task| task["status"] == "queued")
                        .count()
                })
                .unwrap_or(0);
            cycle.rooms.push(RoomCycle {
                room_id,
                authority_epoch: room.authority_epoch,
                lease: Some(lease),
                recovery,
                queued_tasks,
                error,
            });
        }
        Ok(cycle)
    }

    pub fn release_lease(&self, lease: &DriverLease, now: f64) -> Result<Value, String> {
        hermes_sqlite::release_driver_lease(&self.profile_root, lease, now)
    }

    /// Plan and append terminal room effects for one completed task attempt. Event ids are
    /// deterministic, so replaying the same publication is idempotent.
    #[allow(clippy::too_many_arguments)]
    pub fn publish_terminal(
        &self,
        room: &HostedRoomRecord,
        log: &[HostedRoomEvent],
        task: &DiscussionTaskPlan,
        status: &str,
        result: &Value,
        execution_generation: Option<i64>,
        now: f64,
    ) -> Result<PublicationPlan, String> {
        let plan = plan_publication(
            room,
            log,
            task,
            status,
            result,
            execution_generation,
            &self.local_profiles,
        )?;
        apply_publication_plan(&self.profile_root, room, &plan, now)?;
        Ok(plan)
    }
}

/// Append every planned event with its deterministic id; already-present identical events replay.
pub fn apply_publication_plan(
    profile_root: &Path,
    room: &HostedRoomRecord,
    plan: &PublicationPlan,
    now: f64,
) -> Result<(), String> {
    for event in &plan.events {
        append_hosted_room_event(
            profile_root,
            &room.room_id,
            &event.event_id,
            &event.kind,
            &event.actor.to_string(),
            &event.payload.to_string(),
            &event.authority_gateway_id,
            event.authority_epoch,
            None,
            now,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::groups_discussion::DiscussionTaskPlan;
    use hermes_sqlite::{
        admit_driver_task, create_hosted_room, get_driver_task, read_hosted_room_events,
        settle_driver_task, start_driver_task,
    };
    use serde_json::json;

    fn room_and_task(root: &Path) -> (HostedRoomRecord, DiscussionTaskPlan) {
        create_hosted_room(
            root,
            "room",
            "Room",
            r#"[{"member_id":"ada","profile":"research","handle":"ada"},{"member_id":"linus","profile":"build","handle":"linus"}]"#,
            "gw-a",
            10.0,
        )
        .unwrap();
        let room = hermes_sqlite::hosted_room_record(root, "room")
            .unwrap()
            .unwrap();
        let mut task = DiscussionTaskPlan {
            room_id: "room".to_owned(),
            task_id: "dtask:abc123".to_owned(),
            thread_id: "thread-1".to_owned(),
            turn_id: "d1.r0.p0.s1.m0123456789abcdef01234567".to_owned(),
            topic: "Room".to_owned(),
            target_member_id: "ada".to_owned(),
            target_profile: "research".to_owned(),
            prompt: "prompt".to_owned(),
            source_event_seq: 1,
            discussion_event_id: "u1".to_owned(),
            member_index: 0,
            round_index: 0,
            seen_through_seq: 1,
            prompt_digest: "d".repeat(64),
        };
        task.prompt = "prompt".to_owned();
        (room, task)
    }

    #[test]
    fn lease_keeper_renews_periodically_and_reports_lost_lease() {
        let dir = tempfile::tempdir().unwrap();
        let (room, _) = room_and_task(dir.path());
        let lease = acquire_driver_lease(
            dir.path(),
            "room",
            "gw-a",
            room.authority_epoch,
            "pg-1",
            10.0,
            0.0,
        )
        .unwrap();
        let mut keeper = LeaseKeeper::new(lease.clone(), 5.0, 0.0).unwrap();
        assert!(keeper.tick(dir.path(), 10.0, 4.0).unwrap().is_none());
        let renewed = keeper.tick(dir.path(), 10.0, 5.0).unwrap().unwrap();
        assert_eq!(renewed.lease_generation, lease.lease_generation);
        assert!(renewed.expires_at >= 15.0);
        // Losing the lease (released here) fences the next renewal and stays lost.
        hermes_sqlite::release_driver_lease(dir.path(), &renewed, 6.0).unwrap();
        assert!(keeper.renew_now(dir.path(), 10.0, 7.0).is_err());
        assert!(keeper.is_lost());
        assert!(keeper.tick(dir.path(), 10.0, 100.0).is_err());
    }

    #[test]
    fn service_cycle_leases_owned_rooms_recovers_and_publishes_idempotently() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (room, task) = room_and_task(root);
        let service = HostedRoomService::new(
            root,
            "gw-a",
            "pg-1",
            10.0,
            vec!["research".to_owned(), "build".to_owned()],
        );
        admit_driver_task(
            root,
            "room",
            "dtask:abc123",
            "thread-1",
            &task.turn_id,
            "research",
            "prompt",
            1,
            11.0,
        )
        .unwrap();
        let cycle = service.service_cycle(20.0).unwrap();
        assert_eq!(cycle.leased_rooms(), 1);
        assert_eq!(cycle.blocked_rooms(), 0);
        let room_cycle = &cycle.rooms[0];
        assert_eq!(room_cycle.queued_tasks, 1);
        let lease = room_cycle.lease.clone().unwrap();
        // Start the queued task under the service lease, then publish its terminal result.
        let attempt = start_driver_task(
            root,
            &lease,
            "room",
            "dtask:abc123",
            "thread-1",
            &task.turn_id,
            0,
            21.0,
        )
        .unwrap();
        settle_driver_task(
            root,
            &attempt,
            &lease,
            "settle-1",
            "settled",
            r#"{"text":"hello"}"#,
            false,
            22.0,
        )
        .unwrap();
        let log = read_hosted_room_events(root, "room", 0, 100).unwrap();
        let plan = service
            .publish_terminal(
                &room,
                &log,
                &task,
                "settled",
                &json!({"text": "hello"}),
                Some(1),
                23.0,
            )
            .unwrap();
        assert_eq!(plan.events.len(), 2);
        assert_eq!(plan.events[0].kind, "message.member");
        assert_eq!(plan.events[1].kind, "turn.settled");
        let log = read_hosted_room_events(root, "room", 0, 100).unwrap();
        assert_eq!(log.len(), 2);
        // Replaying the same publication appends nothing.
        service
            .publish_terminal(
                &room,
                &log,
                &task,
                "settled",
                &json!({"text": "hello"}),
                Some(1),
                24.0,
            )
            .unwrap();
        assert_eq!(
            read_hosted_room_events(root, "room", 0, 100).unwrap().len(),
            2
        );
        let stored = get_driver_task(root, "room", "dtask:abc123", "thread-1", &task.turn_id)
            .unwrap()
            .unwrap();
        assert_eq!(stored["status"], "settled");
        // A second cycle re-acquires the same live lease without reclaiming it.
        let second = service.service_cycle(25.0).unwrap();
        assert_eq!(
            second.rooms[0].lease.as_ref().unwrap().lease_generation,
            lease.lease_generation
        );
    }
}
