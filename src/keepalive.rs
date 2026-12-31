use std::{collections::HashMap, sync::Mutex, time::Duration};

use serde_json::{Value, json};
use tokio::{
	sync::watch,
	time::{Instant, interval},
};

use crate::{agent::Agent, anthropic::Model};

const TICK: Duration = Duration::from_secs(15);
const REFRESH_AFTER: Duration = Duration::from_secs(255);
const WINDOW: Duration = Duration::from_secs(3600);
const REFRESH_TIMEOUT: Duration = Duration::from_secs(30);

/// The key and the shared part itself, since any difference in it, such as the
/// effort, can be a separate cache.
type EntryKey = (String, String);

struct Entry {
	model: Model,
	body: Value,
	last_start: Instant,
	turn_ended: Instant,
}

/// Keeps the part of the prompt every ticket shares in Claude's cache through quiet
/// spells. A ticket's own text changes every turn, so it can't be reused.
#[derive(Default)]
pub struct KeepAlive {
	entries: Mutex<HashMap<EntryKey, Entry>>,
}

struct Due {
	key: EntryKey,
	model: Model,
	body: Value,
}

fn shared_part(mut body: Value) -> Value {
	if let Value::Object(map) = &mut body {
		map.insert("max_tokens".to_owned(), json!(0));
		map.insert(
			"messages".to_owned(),
			json!([{ "role": "user", "content": "." }]),
		);
		map.remove("cache_control");
		map.remove("stream");
		map.remove("fallbacks");
		if let Some(Value::Array(system)) = map.get_mut("system") {
			system.truncate(1);
		}
	}
	body
}

impl KeepAlive {
	pub fn remember(
		&self,
		key_ref: &str,
		model: Model,
		body: Value,
		last_start: Instant,
	) {
		let body = shared_part(body);
		if let Ok(mut entries) = self.entries.lock() {
			entries.insert(
				(key_ref.to_owned(), body.to_string()),
				Entry {
					model,
					body,
					last_start,
					turn_ended: Instant::now(),
				},
			);
		}
	}

	fn forget(&self, key: &EntryKey) {
		if let Ok(mut entries) = self.entries.lock() {
			entries.remove(key);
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
			.map(|(key, entry)| {
				entry.last_start = now;
				Due {
					key: key.clone(),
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
		.create(&due.key.0, &due.body, deadline)
		.await
	{
		Ok(message) => {
			let usage = message.usage;
			agent
				.report_usage(None, due.model, &usage, &due.key.0)
				.await;
			if usage.cache_read_input_tokens == 0 {
				tracing::info!(
					model = due.model.tier(),
					"the cache is gone, stopping refreshes"
				);
				agent.keepalive.forget(&due.key);
			}
		}
		Err(error) => {
			tracing::warn!(model = due.model.tier(), %error, "a cache refresh failed");
			agent.keepalive.forget(&due.key);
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

	use super::{KeepAlive, REFRESH_AFTER};
	use crate::anthropic::Model;

	#[test]
	fn one_refresh_covers_every_ticket_and_leaves_its_text_out() {
		let keepalive = KeepAlive::default();
		let started = Instant::now();
		let turn = |model: &str, ticket: &str| {
			json!({
				"model": model,
				"system": [
					{ "type": "text", "text": "rules", "cache_control": { "type": "ephemeral" } },
					{ "type": "text", "text": "persona" }
				],
				"tools": ["reply"],
				"cache_control": { "type": "ephemeral" },
				"messages": [{ "role": "user", "content": ticket }]
			})
		};
		keepalive.remember("k", Model::Sonnet, turn("sonnet", "one"), started);
		keepalive.remember("k", Model::Sonnet, turn("sonnet", "two"), started);
		keepalive.remember("k", Model::Opus, turn("opus", "three"), started);
		assert!(keepalive.due(started).is_empty());
		let due = keepalive.due(started + REFRESH_AFTER);
		assert_eq!(due.len(), 2);
		for due in due {
			assert_eq!(
				due.body,
				json!({
					"model": due.model.tier(),
					"max_tokens": 0,
					"system": [
						{ "type": "text", "text": "rules", "cache_control": { "type": "ephemeral" } }
					],
					"tools": ["reply"],
					"messages": [{ "role": "user", "content": "." }]
				})
			);
		}
	}
}
