use std::{
	collections::{HashMap, HashSet},
	sync::{Arc, Mutex},
	time::Duration
};

use tokio::{
	sync::{Notify, Semaphore, watch},
	task::JoinSet,
	time::{Instant, sleep_until, timeout}
};
use uuid::Uuid;

use crate::{
	agent::Agent,
	events,
	turn::{self, Disposition}
};

const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(5);
const IDLE: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Slot {
	due: Option<Instant>,
	running: bool,
	retried: bool,
	recheck: bool,
	wake: Option<String>
}

pub struct Scheduler {
	slots: Mutex<HashMap<Uuid, Slot>>,
	wake: Notify,
	only: Option<HashSet<Uuid>>
}

impl Scheduler {
	pub fn new(only: Option<HashSet<Uuid>>) -> Self {
		Self {
			slots: Mutex::default(),
			wake: Notify::new(),
			only
		}
	}

	/// `wake` is the backend's reason for waking the ticket, such as "audit",
	/// and is handed to the next turn.
	pub fn schedule(&self, ticket_id: Uuid, due: Instant, wake: Option<String>) -> bool {
		if self
			.only
			.as_ref()
			.is_some_and(|only| !only.contains(&ticket_id))
		{
			tracing::debug!(ticket = %ticket_id, "skipping a ticket outside SUPPORT_AGENT_TICKETS");
			return false;
		}
		if let Ok(mut slots) = self.slots.lock() {
			let slot = slots.entry(ticket_id).or_default();
			slot.due = Some(slot.due.map_or(due, |current| current.min(due)));
			slot.recheck |= slot.running;
			add_wake(&mut slot.wake, wake);
		}
		self.wake.notify_one();
		true
	}

	fn take_due(&self, now: Instant, limit: usize) -> Vec<(Uuid, bool, Option<String>)> {
		let Ok(mut slots) = self.slots.lock() else {
			return Vec::new();
		};
		let mut due: Vec<(Instant, Uuid)> = slots
			.iter()
			.filter(|(_, slot)| !slot.running)
			.filter_map(|(id, slot)| slot.due.filter(|at| *at <= now).map(|at| (at, *id)))
			.collect();
		due.sort();
		due.truncate(limit);
		due.into_iter()
			.filter_map(|(_, id)| {
				let slot = slots.get_mut(&id)?;
				slot.running = true;
				slot.due = None;
				Some((id, std::mem::take(&mut slot.recheck), slot.wake.take()))
			})
			.collect()
	}

	fn put_back(
		&self,
		ticket_id: Uuid,
		due: Instant,
		recheck: bool,
		wake: Option<String>
	) {
		if let Ok(mut slots) = self.slots.lock() {
			let slot = slots.entry(ticket_id).or_default();
			slot.running = false;
			add_wake(&mut slot.wake, wake);
			slot.due = Some(slot.due.map_or(due, |current| current.min(due)));
			slot.recheck |= recheck;
		}
	}

	fn next_due(&self) -> Option<Instant> {
		self.slots.lock().ok().and_then(|slots| {
			slots
				.values()
				.filter(|slot| !slot.running)
				.filter_map(|slot| slot.due)
				.min()
		})
	}

	fn finish(&self, ticket_id: Uuid, disposition: Disposition, wake: Option<String>) {
		if let Ok(mut slots) = self.slots.lock() {
			let now = Instant::now();
			let slot = slots.entry(ticket_id).or_default();
			slot.running = false;
			let later = |slot: &mut Slot, at: Instant| {
				slot.due = Some(slot.due.map_or(at, |current| current.min(at)));
			};
			let retry = match disposition {
				Disposition::RetryAfter(wait) => {
					later(slot, now + wait);
					true
				}
				Disposition::Failed if !slot.retried => {
					slot.retried = true;
					later(slot, now + RETRY_AFTER_FAILURE);
					true
				}
				Disposition::Done | Disposition::Drop | Disposition::Failed => {
					slot.retried = false;
					false
				}
			};
			// A retry hasn't handled this turn's reasons yet, so it keeps them
			// alongside any a newer event brought. A finished turn's are spent.
			if retry {
				add_wake(&mut slot.wake, wake);
			}
			if slot.due.is_none() && !slot.retried {
				slots.remove(&ticket_id);
			}
		}
		self.wake.notify_one();
	}
}

fn add_wake(slot: &mut Option<String>, wake: Option<String>) {
	let Some(wake) = wake else { return };
	let Some(current) = slot else {
		*slot = Some(wake);
		return;
	};
	for reason in wake.split(", ") {
		if !current.split(", ").any(|known| known == reason) {
			current.push_str(", ");
			current.push_str(reason);
		}
	}
}

pub async fn run(
	agent: Arc<Agent>,
	scheduler: Arc<Scheduler>,
	mut shutdown: watch::Receiver<bool>
) {
	let permits = Arc::new(Semaphore::new(agent.config.concurrency));
	let mut tasks = JoinSet::new();
	loop {
		if *shutdown.borrow() {
			break;
		}
		let now = Instant::now();
		for (ticket_id, recheck, wake) in
			scheduler.take_due(now, permits.available_permits())
		{
			let Ok(permit) = permits.clone().try_acquire_owned() else {
				scheduler.put_back(ticket_id, now, recheck, wake);
				continue;
			};
			let agent = agent.clone();
			let scheduler = scheduler.clone();
			tasks.spawn(async move {
				let disposition =
					if recheck && !events::still_waiting(&agent, ticket_id).await {
						tracing::debug!(ticket = %ticket_id, "the last turn already covered this ticket");
						Disposition::Done
					} else {
						turn::run(agent, ticket_id, wake.clone()).await
					};
				drop(permit);
				scheduler.finish(ticket_id, disposition, wake);
			});
		}
		let wake_at = scheduler.next_due().unwrap_or(now + IDLE).max(now);
		tokio::select! {
			() = sleep_until(wake_at) => {}
			() = scheduler.wake.notified() => {}
			_ = shutdown.changed() => {}
			Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
		}
	}
	if tasks.is_empty() {
		return;
	}
	tracing::info!(running = tasks.len(), "waiting for running turns to finish");
	let grace = agent.config.shutdown_grace;
	if timeout(grace, async { while tasks.join_next().await.is_some() {} })
		.await
		.is_err()
	{
		tracing::warn!(
			running = tasks.len(),
			"turns still running after the grace period were stopped; their locks \
			 expire on their own"
		);
		tasks.abort_all();
	}
}

#[cfg(test)]
mod tests {
	use tokio::time::Instant;
	use uuid::Uuid;

	use super::Scheduler;
	use crate::turn::Disposition;

	#[test]
	fn wake_reason_survives_a_retry() {
		let scheduler = Scheduler::new(None);
		let ticket = Uuid::now_v7();
		let now = Instant::now();
		scheduler.schedule(ticket, now, Some("audit".to_owned()));
		scheduler.schedule(ticket, now, None);
		let taken = scheduler.take_due(now, 1);
		assert_eq!(taken, vec![(ticket, false, Some("audit".to_owned()))]);
		scheduler.finish(ticket, Disposition::Failed, Some("audit".to_owned()));
		let retry = scheduler.next_due().expect("a failed turn is retried");
		assert_eq!(scheduler.take_due(retry, 1)[0].2.as_deref(), Some("audit"));
		scheduler.finish(ticket, Disposition::Done, None);
		assert!(scheduler.next_due().is_none());
	}

	#[test]
	fn failed_turn_keeps_its_reason_through_a_new_event() {
		let scheduler = Scheduler::new(None);
		let ticket = Uuid::now_v7();
		let now = Instant::now();
		scheduler.schedule(ticket, now, Some("audit".to_owned()));
		scheduler.take_due(now, 1);
		scheduler.schedule(ticket, now, None);
		scheduler.finish(ticket, Disposition::Failed, Some("audit".to_owned()));
		assert_eq!(
			scheduler.take_due(now, 1),
			vec![(ticket, true, Some("audit".to_owned()))]
		);
	}

	#[test]
	fn coalesced_wake_reasons_are_all_kept() {
		let scheduler = Scheduler::new(None);
		let ticket = Uuid::now_v7();
		let now = Instant::now();
		scheduler.schedule(ticket, now, Some("tracked_open".to_owned()));
		scheduler.schedule(ticket, now, Some("audit".to_owned()));
		scheduler.schedule(ticket, now, Some("audit".to_owned()));
		let taken = scheduler.take_due(now, 1);
		assert_eq!(taken[0].2.as_deref(), Some("tracked_open, audit"));
		scheduler.schedule(ticket, now, Some("snooze_end".to_owned()));
		scheduler.finish(ticket, Disposition::Failed, taken[0].2.clone());
		assert_eq!(
			scheduler.take_due(now, 1)[0].2.as_deref(),
			Some("snooze_end, tracked_open, audit")
		);
	}

	#[test]
	fn follow_up_drops_the_finished_wake_reason() {
		let scheduler = Scheduler::new(None);
		let ticket = Uuid::now_v7();
		let now = Instant::now();
		scheduler.schedule(ticket, now, Some("audit".to_owned()));
		scheduler.take_due(now, 1);
		scheduler.schedule(ticket, now, None);
		scheduler.finish(ticket, Disposition::Done, Some("audit".to_owned()));
		assert_eq!(scheduler.take_due(now, 1), vec![(ticket, true, None)]);
	}
}
