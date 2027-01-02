use std::{sync::Arc, time::Duration};

use chrono::{DateTime, Utc};
use futures::StreamExt;
use reqwest::{Client, StatusCode, header::ACCEPT};
use serde_json::{Value, json};
use tokio::{
	sync::watch,
	time::{Instant, sleep, timeout},
};
use uuid::Uuid;

use crate::{
	agent::Agent,
	backend::{CallFailure, RUN_HEADER, TOKEN_HEADER, TOKEN_HINT},
	scheduler::Scheduler,
};

const IDLE_LIMIT: Duration = Duration::from_secs(90);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const SETTLE: Duration = Duration::from_secs(2);
const EVENTS: [&str; 8] = [
	"ticket_created",
	"message",
	"whisper",
	ANSWER_WHISPER,
	"incident_updated",
	"solve_check",
	"audit",
	"wake",
];

/// A staff whisper on a ticket the agent doesn't own.
pub const ANSWER_WHISPER: &str = "answer_whisper";

fn due_at(ready_at: Option<&Value>) -> Instant {
	let now = Instant::now();
	let Some(ready) = ready_at
		.and_then(Value::as_str)
		.and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
	else {
		return now + SETTLE;
	};
	let wait = (ready.with_timezone(&Utc) - Utc::now())
		.to_std()
		.unwrap_or_default();
	now + wait.max(SETTLE)
}

fn wake_of(kind: Option<&str>, data: &Value, key: &str) -> Option<String> {
	match kind {
		Some(kind @ ("audit" | ANSWER_WHISPER)) => Some(kind.to_owned()),
		Some("wake") => data.get(key).and_then(Value::as_str).map(str::to_owned),
		_ => None,
	}
}

fn ticket_of(data: &Value) -> Option<Uuid> {
	data.get("ticket_id")
		.and_then(Value::as_str)
		.and_then(|id| Uuid::parse_str(id).ok())
}

async fn work(agent: &Agent) -> Result<Vec<Value>, CallFailure> {
	let work = agent
		.backend
		.call("support_agent_work", json!({ "whispers": true }))
		.await?;
	Ok(work.as_array().cloned().unwrap_or_default())
}

/// Why the ticket waits for the agent, one reason per kind of work.
pub async fn waiting_for(
	agent: &Agent,
	ticket_id: Uuid,
) -> Result<Vec<String>, CallFailure> {
	Ok(work(agent)
		.await?
		.iter()
		.filter(|item| ticket_of(item) == Some(ticket_id))
		.filter_map(|item| item.get("reason").and_then(Value::as_str))
		.map(str::to_owned)
		.collect())
}

pub async fn still_waiting(agent: &Agent, ticket_id: Uuid) -> bool {
	waiting_for(agent, ticket_id)
		.await
		.map_or(true, |reasons| !reasons.is_empty())
}

pub async fn catch_up(agent: &Agent, scheduler: &Scheduler) {
	match work(agent).await {
		Ok(items) => {
			let mut picked = 0;
			for item in &items {
				let Some(ticket_id) = ticket_of(item) else {
					continue;
				};
				let reason = item.get("reason").and_then(Value::as_str);
				let ready = (reason == Some("message"))
					.then(|| item.get("ready_at"))
					.flatten();
				if scheduler.schedule(
					ticket_id,
					due_at(ready),
					wake_of(reason, item, "wake"),
				) {
					picked += 1;
				}
			}
			if picked > 0 {
				tracing::info!(tickets = picked, "picked up waiting tickets");
			}
		}
		Err(error) => tracing::warn!(%error, "couldn't read the agent's work list"),
	}
}

fn dispatch(name: &str, data: &str, scheduler: &Scheduler) -> bool {
	if name == "resync" {
		return true;
	}
	if !EVENTS.contains(&name) {
		return false;
	}
	let Ok(data) = serde_json::from_str::<Value>(data) else {
		tracing::warn!(event = name, "an event's data didn't parse");
		return false;
	};
	let Some(ticket_id) = ticket_of(&data) else {
		return false;
	};
	let due = if name == "message" {
		due_at(data.get("ready_at"))
	} else {
		Instant::now() + SETTLE
	};
	tracing::debug!(event = name, ticket = %ticket_id, "event");
	scheduler.schedule(ticket_id, due, wake_of(Some(name), &data, "reason"));
	false
}

#[derive(Default)]
pub struct Parser {
	buffer: Vec<u8>,
	event: String,
	data: String,
}

impl Parser {
	pub fn push(&mut self, chunk: &[u8], mut on_event: impl FnMut(&str, &str)) {
		self.buffer.extend_from_slice(chunk);
		while let Some(end) = self.buffer.iter().position(|byte| *byte == b'\n') {
			let line: Vec<u8> = self.buffer.drain(..=end).collect();
			let line = String::from_utf8_lossy(&line);
			let line = line.trim_end_matches(['\n', '\r']);
			if line.is_empty() {
				if !self.data.is_empty() || !self.event.is_empty() {
					let name = if self.event.is_empty() {
						"message"
					} else {
						&self.event
					};
					on_event(name, self.data.trim_end_matches('\n'));
				}
				self.event.clear();
				self.data.clear();
				continue;
			}
			if line.starts_with(':') {
				continue;
			}
			let (field, value) = line.split_once(':').unwrap_or((line, ""));
			let value = value.strip_prefix(' ').unwrap_or(value);
			match field {
				"event" => value.clone_into(&mut self.event),
				"data" => {
					self.data.push_str(value);
					self.data.push('\n');
				}
				_ => {}
			}
		}
	}
}

async fn listen(
	agent: &Arc<Agent>,
	scheduler: &Arc<Scheduler>,
	http: &Client,
	run_id: Uuid,
	shutdown: &mut watch::Receiver<bool>,
	stream: &watch::Sender<bool>,
) -> Result<(), String> {
	let url = format!("{}/v1/agent/support/events", agent.config.backend_url);
	let response = http
		.get(&url)
		.header(TOKEN_HEADER, agent.config.token.expose())
		.header(RUN_HEADER, run_id.to_string())
		.header(ACCEPT, "text/event-stream")
		.send()
		.await
		.map_err(|error| error.without_url().to_string())?;
	let status = response.status();
	if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
		agent.backend.note_denied();
		let message = response
			.json::<Value>()
			.await
			.ok()
			.and_then(|body| {
				body.get("message")
					.and_then(Value::as_str)
					.map(str::to_owned)
			})
			.unwrap_or_default();
		if message.contains("is off") {
			return Err(format!("the event stream answered {status}: {message}"));
		}
		tracing::error!(%status, message, "the event stream refused the worker's token: {TOKEN_HINT}");
		return Err(format!("the event stream answered {status}"));
	}
	if !status.is_success() {
		return Err(format!("the event stream answered {status}"));
	}
	tracing::info!("listening for agent events");
	stream.send_replace(true);
	{
		let agent = agent.clone();
		let scheduler = scheduler.clone();
		tokio::spawn(async move { catch_up(&agent, &scheduler).await });
	}
	let mut stream = response.bytes_stream();
	let mut parser = Parser::default();
	loop {
		let chunk = tokio::select! {
			chunk = timeout(IDLE_LIMIT, stream.next()) => chunk,
			_ = shutdown.changed() => return Ok(())
		};
		let chunk = match chunk {
			Err(_) => return Err("the event stream went quiet".to_owned()),
			Ok(None) => return Err("the event stream ended".to_owned()),
			Ok(Some(Err(error))) => return Err(error.without_url().to_string()),
			Ok(Some(Ok(chunk))) => chunk,
		};
		let mut resync = false;
		parser.push(&chunk, |name, data| {
			resync |= dispatch(name, data, scheduler);
		});
		if resync {
			tracing::info!("the backend dropped events, reading the work list");
			let agent = agent.clone();
			let scheduler = scheduler.clone();
			tokio::spawn(async move { catch_up(&agent, &scheduler).await });
		}
	}
}

pub async fn run(
	agent: Arc<Agent>,
	scheduler: Arc<Scheduler>,
	http: Client,
	run_id: Uuid,
	mut shutdown: watch::Receiver<bool>,
	stream: watch::Sender<bool>,
) {
	let mut backoff = Duration::from_secs(1);
	loop {
		if *shutdown.borrow() {
			return;
		}
		let connected_at = Instant::now();
		let listened =
			listen(&agent, &scheduler, &http, run_id, &mut shutdown, &stream).await;
		stream.send_replace(false);
		match listened {
			Ok(()) => return,
			Err(error) => tracing::warn!(%error, "lost the event stream"),
		}
		if connected_at.elapsed() > MAX_BACKOFF {
			backoff = Duration::from_secs(1);
		}
		tokio::select! {
			() = sleep(backoff) => {}
			_ = shutdown.changed() => return
		}
		backoff = (backoff * 2).min(MAX_BACKOFF);
	}
}

pub async fn poll(
	agent: Arc<Agent>,
	scheduler: Arc<Scheduler>,
	mut shutdown: watch::Receiver<bool>,
	mut stream: watch::Receiver<bool>,
) {
	loop {
		let wait = if *stream.borrow_and_update() {
			agent.config.work_poll
		} else {
			agent.config.down_poll
		};
		tokio::select! {
			() = sleep(wait) => {}
			changed = stream.changed() => {
				if changed.is_err() {
					return;
				}
				continue;
			}
			_ = shutdown.changed() => return
		}
		if *shutdown.borrow() {
			return;
		}
		catch_up(&agent, &scheduler).await;
	}
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::{Parser, wake_of};

	#[test]
	fn a_character_split_between_chunks_survives() {
		let mut parser = Parser::default();
		let mut seen = Vec::new();
		for byte in "data: é ✓\n\n".as_bytes() {
			parser.push(&[*byte], |_, data| seen.push(data.to_owned()));
		}
		assert_eq!(seen, ["é ✓"]);
	}

	#[test]
	fn audits_wake_as_audit() {
		let event = json!({ "ticket_id": "x", "kind": "stalled" });
		assert_eq!(
			wake_of(Some("audit"), &event, "reason").as_deref(),
			Some("audit")
		);
		let item = json!({ "reason": "audit", "wake": null });
		assert_eq!(
			wake_of(Some("audit"), &item, "wake").as_deref(),
			Some("audit")
		);
		let wake = json!({ "reason": "snooze_end" });
		assert_eq!(
			wake_of(Some("wake"), &wake, "reason").as_deref(),
			Some("snooze_end")
		);
		assert_eq!(wake_of(Some("message"), &wake, "reason"), None);
		let item = json!({ "reason": "wake", "wake": "file_bug" });
		assert_eq!(
			wake_of(Some("wake"), &item, "wake").as_deref(),
			Some("file_bug")
		);
	}
}
