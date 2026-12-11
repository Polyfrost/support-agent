use std::{
	collections::HashMap,
	sync::{Arc, Mutex, RwLock},
	time::Duration
};

use serde_json::{Value, json};
use tokio::{sync::watch, time::sleep};
use uuid::Uuid;

use crate::{
	anthropic::{Anthropic, Model, Usage},
	backend::Backend,
	config::Config,
	keepalive::KeepAlive,
	tools
};

pub const PROMPT_VERSION: &str = "agent-v3-2026-12-11";
const PREVIOUS_PROMPT_VERSION: &str = "agent-v2-2026-12-08";
const SYSTEM: &str = include_str!("prompts/system.txt");
const PREVIOUS_SYSTEM: &str = include_str!("prompts/system-previous.txt");
const PROMPTS: [(&str, &str); 2] = [
	(PROMPT_VERSION, SYSTEM),
	(PREVIOUS_PROMPT_VERSION, PREVIOUS_SYSTEM)
];
const PERSONA: &str = include_str!("prompts/persona.txt");
pub const CLASSIFY: &str = include_str!("prompts/classify.txt");
pub const DIGEST: &str = include_str!("prompts/digest.txt");
pub const MACRO: &str = include_str!("prompts/macro.txt");
const DEFAULT_PERSONA: &str = "Frost";
const LIBRARY_REFRESH: Duration = Duration::from_mins(15);

fn entries(value: &Value) -> Vec<&Value> {
	value
		.get("items")
		.and_then(Value::as_array)
		.map(|items| items.iter().collect())
		.unwrap_or_default()
}

fn field<'a>(value: &'a Value, key: &str) -> &'a str {
	value.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn index(articles: Option<&Value>, macros: Option<&Value>) -> String {
	let rows = |value: Option<&Value>, name: &str| -> Vec<String> {
		let mut rows: Vec<String> = value
			.map(entries)
			.unwrap_or_default()
			.into_iter()
			.filter(|entry| entry.get("stale").and_then(Value::as_bool) != Some(true))
			.map(|entry| {
				format!(
					"- {} | {} | {}",
					field(entry, "id"),
					field(entry, "category"),
					field(entry, name)
				)
			})
			.collect();
		rows.sort();
		rows
	};
	let mut sections = Vec::new();
	let articles = rows(articles, "title");
	if !articles.is_empty() {
		sections.push(format!(
			"# Knowledgebase index\n\nid | category | title. Read the full text with \
			 search_articles before you answer from an article.\n\n{}",
			articles.join("\n")
		));
	}
	let macros = rows(macros, "name");
	if !macros.is_empty() {
		sections.push(format!(
			"# Macro index\n\nid | category | name. Read a macro filled in for the \
			 ticket with read_macro before you send it.\n\n{}",
			macros.join("\n")
		));
	}
	sections.join("\n\n")
}

pub fn prompt_version(requested: Option<&str>) -> Result<&'static str, &str> {
	let Some(requested) = requested.map(str::trim).filter(|text| !text.is_empty())
	else {
		return Ok(PREVIOUS_PROMPT_VERSION);
	};
	PROMPTS
		.iter()
		.find(|(version, _)| *version == requested)
		.map(|(version, _)| *version)
		.ok_or(requested)
}

pub fn prompt_versions() -> Vec<&'static str> {
	PROMPTS.iter().map(|(version, _)| *version).collect()
}

fn system_text(version: &str) -> &'static str {
	PROMPTS
		.iter()
		.find(|(known, _)| *known == version)
		.map_or(SYSTEM, |(_, text)| text)
		.trim_end()
}

fn duration_words(secs: u64) -> String {
	let (count, unit) = match secs {
		0 => (0, "second"),
		_ if secs.is_multiple_of(86_400) => (secs / 86_400, "day"),
		_ if secs.is_multiple_of(3_600) => (secs / 3_600, "hour"),
		_ if secs.is_multiple_of(60) => (secs / 60, "minute"),
		_ => (secs, "second")
	};
	if count == 1 {
		format!("1 {unit}")
	} else {
		format!("{count} {unit}s")
	}
}

pub struct Agent {
	pub config: Config,
	pub backend: Backend,
	pub anthropic: Anthropic,
	pub keepalive: KeepAlive,
	pub digests: Mutex<HashMap<String, String>>,
	pub run_id: Uuid,
	library: RwLock<String>,
	tools: Value
}

impl Agent {
	pub fn new(
		config: Config,
		backend: Backend,
		anthropic: Anthropic,
		run_id: Uuid
	) -> Self {
		Self {
			config,
			backend,
			anthropic,
			keepalive: KeepAlive::default(),
			digests: Mutex::new(HashMap::new()),
			run_id,
			library: RwLock::default(),
			tools: tools::definitions()
		}
	}

	pub fn tools(&self) -> &Value { &self.tools }

	pub fn system_blocks(
		&self,
		prompt_version: &str,
		persona: Option<&str>,
		link_approval_timeout_secs: Option<u64>
	) -> Value {
		let timeout = link_approval_timeout_secs
			.map_or_else(|| self.config.link_approval_timeout.clone(), duration_words);
		let system = system_text(prompt_version).replace("{{link_approval_timeout}}", &timeout);
		let name = persona
			.map(str::trim)
			.filter(|name| !name.is_empty())
			.unwrap_or(DEFAULT_PERSONA);
		let style = self.config.personas.get(name).map_or("", String::as_str);
		let persona = PERSONA
			.trim_end()
			.replace("{{persona_name}}", name)
			.replace("{{persona_style}}", style);
		let library = self
			.library
			.read()
			.map(|library| library.clone())
			.unwrap_or_default();
		let stable = if library.is_empty() {
			system
		} else {
			format!("{system}\n\n{library}")
		};
		json!([
			{ "type": "text", "text": stable, "cache_control": { "type": "ephemeral" } },
			{ "type": "text", "text": persona.trim_end() }
		])
	}

	pub async fn report_usage(
		&self,
		turn_id: Option<Uuid>,
		model: Model,
		usage: &Usage,
		key_ref: &str
	) {
		let body = json!({
			"run_id": self.run_id,
			"turn_id": turn_id,
			"model": model.id(),
			"tokens_in": usage.prompt(),
			"tokens_out": usage.output_tokens,
			"cost_usd": usage.cost(model),
			"key_ref": key_ref
		});
		if let Err(error) = self
			.backend
			.call("support_agent_usage", json!({ "body": body }))
			.await
		{
			tracing::warn!(%error, model = model.id(), "couldn't report usage");
		}
	}

	pub async fn refresh_library(&self) {
		let articles = self
			.backend
			.call("support_agent_articles", json!({}))
			.await
			.ok();
		let macros = self
			.backend
			.call("support_agent_macros", json!({}))
			.await
			.ok();
		if articles.is_none() && macros.is_none() {
			return;
		}
		let fresh = index(articles.as_ref(), macros.as_ref());
		if let Ok(mut library) = self.library.write()
			&& *library != fresh
		{
			tracing::info!(
				bytes = fresh.len(),
				"the Knowledgebase and macro index changed"
			);
			*library = fresh;
		}
	}
}

pub async fn library(agent: Arc<Agent>, mut shutdown: watch::Receiver<bool>) {
	loop {
		agent.refresh_library().await;
		tokio::select! {
			() = sleep(LIBRARY_REFRESH) => {}
			_ = shutdown.changed() => return
		}
	}
}
