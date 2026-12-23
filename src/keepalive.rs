use std::{collections::HashMap, sync::Mutex, time::Duration};

use serde_json::{Value, json};
use tokio::{
	sync::watch,
	time::{Instant, interval},
};
use uuid::Uuid;

use crate::{agent::Agent, anthropic::Model};

const TICK: Duration = Duration::from_secs(15);
const REFRESH_AFTER: Duration = Duration::from_secs(255);
const WINDOW: Duration = Duration::from_secs(3600);
const REFRESH_TIMEOUT: Duration = Duration::from_secs(30);

struct Entry {
	key_ref: String,
	model: Model,
	body: Value,
	last_start: Instant,
	turn_ended: Instant,
}

#[derive(Default)]
pub struct KeepAlive {
	entries: Mutex<HashMap<Uuid, Entry>>,
}

struct Due {
	ticket_id: Uuid,
	key_ref: String,
	model: Model,
	body: Value,
}

fn has_image(body: &Value) -> bool {
	body["messages"]
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(|message| message["content"].as_array())
		.flatten()
		.any(|block| block["type"] == "image")
}

impl KeepAlive {
	pub fn remember(
		&self,
		ticket_id: Uuid,
		key_ref: &str,
		model: Model,
		mut body: Value,
		last_start: Instant,
	) {
		// Player images make the request large, not worth an hour of cache refreshes.
		if has_image(&body) {
			return;
		}
		if let Value::Object(map) = &mut body {
			map.insert("max_tokens".to_owned(), json!(0));
			map.remove("stream");
			map.remove("fallbacks");
		}
		if let Ok(mut entries) = self.entries.lock() {
			entries.insert(
				ticket_id,
				Entry {
					key_ref: key_ref.to_owned(),
					model,
					body,
					last_start,
					turn_ended: Instant::now(),
				},
			);
		}
	}

	pub fn forget(&self, ticket_id: Uuid) {
		if let Ok(mut entries) = self.entries.lock() {
			entries.remove(&ticket_id);
		}
	}

	fn due(&self, now: Instant) -> Vec<Due> {
		let Ok(mut entries) = self.entries.lock() else {
			return Vec::new();
		};
		entries.retain(|_, entry| now.duration_since(entry.turn_ended) < WINDOW);
		entries
			.iter_mut()
			.filter(|(_, entry)| now.duration_since(entry.last_start) >= REFRESH_AFTER)
			.map(|(ticket_id, entry)| {
				entry.last_start = now;
				Due {
					ticket_id: *ticket_id,
					key_ref: entry.key_ref.clone(),
					model: entry.model,
					body: entry.body.clone(),
				}
			})
			.collect()
	}
}

async fn refresh(agent: &Agent, due: Due) {
	let deadline = Instant::now() + REFRESH_TIMEOUT;
	match agent
		.anthropic
		.create(&due.key_ref, &due.body, deadline)
		.await
	{
		Ok(message) => {
			let usage = message.usage;
			agent
				.report_usage(None, due.model, &usage, &due.key_ref)
				.await;
			if usage.cache_read_input_tokens == 0 {
				tracing::info!(ticket = %due.ticket_id, "the cache is gone, stopping refreshes");
				agent.keepalive.forget(due.ticket_id);
			}
		}
		Err(error) => {
			tracing::warn!(ticket = %due.ticket_id, %error, "a cache refresh failed");
			agent.keepalive.forget(due.ticket_id);
		}
	}
}

pub async fn run(agent: std::sync::Arc<Agent>, mut shutdown: watch::Receiver<bool>) {
	let mut ticker = interval(TICK);
	loop {
		tokio::select! {
			_ = ticker.tick() => {}
			_ = shutdown.changed() => return
		}
		if *shutdown.borrow() {
			return;
		}
		for due in agent.keepalive.due(Instant::now()) {
			let agent = agent.clone();
			tokio::spawn(async move { refresh(&agent, due).await });
		}
	}
}

#[cfg(test)]
mod tests {
	use serde_json::json;
	use tokio::time::Instant;
	use uuid::Uuid;

	use super::KeepAlive;
	use crate::anthropic::Model;

	#[test]
	fn requests_with_images_are_not_kept_alive() {
		let keepalive = KeepAlive::default();
		let image = json!({ "messages": [{ "role": "user", "content": [
			{ "type": "text", "text": "ticket" },
			{ "type": "image", "source": { "type": "base64", "media_type": "image/jpeg", "data": "" } }
		] }] });
		let text = json!({ "messages": [{ "role": "user", "content": "ticket" }] });
		let (with, without) = (Uuid::now_v7(), Uuid::now_v7());
		keepalive.remember(with, "k", Model::Sonnet, image, Instant::now());
		keepalive.remember(without, "k", Model::Sonnet, text, Instant::now());
		let entries = keepalive.entries.lock().unwrap();
		assert!(!entries.contains_key(&with));
		assert!(entries.contains_key(&without));
	}
}
