use std::{
	collections::{HashMap, HashSet},
	sync::{Arc, Mutex, RwLock},
	time::Duration,
};

use reqwest::Client;
use serde_json::{Value, json};
use tokio::{
	sync::watch,
	time::{Instant, sleep},
};
use uuid::Uuid;

use crate::{
	anthropic::{Anthropic, Model, Usage},
	backend::Backend,
	config::Config,
	keepalive::KeepAlive,
	mods::Mods,
	persona,
	render::RawSlice,
	repos::Repos,
	sentry::Sentry,
	tools,
};

pub const PROMPT_VERSION: &str = "agent-v7-2026-12-22";
const PREVIOUS_PROMPT_VERSION: &str = "agent-v6-2026-12-18";
const SYSTEM: &str = include_str!("prompts/system.txt");
const PREVIOUS_SYSTEM: &str = include_str!("prompts/system-previous.txt");
const PROMPTS: [(&str, &str); 2] = [
	(PROMPT_VERSION, SYSTEM),
	(PREVIOUS_PROMPT_VERSION, PREVIOUS_SYSTEM),
];
const PERSONA: &str = include_str!("prompts/persona.txt");
const DEFAULT_STYLE: &str = include_str!("prompts/style.txt");
pub const CLASSIFY: &str = include_str!("prompts/classify.txt");
pub const DIGEST: &str = include_str!("prompts/digest.txt");
pub const MACRO: &str = include_str!("prompts/macro.txt");
pub const FILING: &str = include_str!("prompts/filing.txt");
pub const WHISPER: &str = include_str!("prompts/whisper.txt");
pub const ASKED: &str = include_str!("prompts/asked.txt");
pub const CHECK_IN: &str = include_str!("prompts/check-in.txt");
const DEFAULT_PERSONA: &str = "Frost";

pub type CachedDigest = (String, Vec<RawSlice>, Instant);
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

fn list<'a>(value: Option<&'a Value>, key: &str) -> &'a [Value] {
	value
		.and_then(|value| value.get(key))
		.and_then(Value::as_array)
		.map_or(&[], Vec::as_slice)
}

fn catalog(projects: Option<&Value>) -> Vec<String> {
	let mut sections = Vec::new();
	let mut rows: Vec<String> = list(projects, "projects")
		.iter()
		.map(|project| {
			let repo = field(project, "github_repo");
			let bundles = if project.get("in_oneclient_bundles").and_then(Value::as_bool)
				== Some(true)
			{
				" | OneClient bundles"
			} else {
				""
			};
			format!(
				"- {} | {} | {} | {}{bundles}",
				field(project, "id"),
				field(project, "slug"),
				field(project, "name"),
				if repo.is_empty() { "none" } else { repo }
			)
		})
		.collect();
	rows.sort_by_key(|row| row.split(" | ").nth(2).map(str::to_lowercase));
	if !rows.is_empty() {
		sections.push(format!(
			"# Projects\n\nid | slug | name | GitHub repo. Use the id in project_ids, \
			 release_notes, add_release_watch and snooze_release.\n\n{}",
			rows.join("\n")
		));
	}
	let repos: Vec<String> = list(projects, "repos")
		.iter()
		.filter_map(Value::as_str)
		.map(|repo| format!("- {repo}"))
		.collect();
	if !repos.is_empty() {
		sections.push(format!(
			"# Issue repos\n\nsearch_issues, file_issue and link_issue only work in \
			 these repos:\n\n{}",
			repos.join("\n")
		));
	}
	sections
}

fn index(
	articles: Option<&Value>,
	macros: Option<&Value>,
	projects: Option<&Value>,
) -> String {
	let rows = |value: Option<&Value>, name: &str, keep_stale: bool| -> Vec<String> {
		let mut rows: Vec<String> = value
			.map(entries)
			.unwrap_or_default()
			.into_iter()
			.filter_map(|entry| {
				let stale = entry.get("stale").and_then(Value::as_bool) == Some(true);
				if stale && !keep_stale {
					return None;
				}
				Some(format!(
					"- {} | {} | {}{}",
					field(entry, "id"),
					field(entry, "category"),
					field(entry, name),
					if stale { " | stale" } else { "" }
				))
			})
			.collect();
		rows.sort();
		rows
	};
	let mut sections = catalog(projects);
	let articles = rows(articles, "title", true);
	if !articles.is_empty() {
		sections.push(format!(
			"# Knowledgebase index\n\nid | category | title, with stale on articles \
			 that weren't checked recently. The best matches for the ticket come with \
			 the turn in <kb_articles>; read any other article with read_article before \
			 you answer from it.\n\n{}",
			articles.join("\n")
		));
	}
	let macros = rows(macros, "name", false);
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
	let Some(requested) = requested.map(str::trim).filter(|text| !text.is_empty()) else {
		return Ok(PROMPT_VERSION);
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
		_ => (secs, "second"),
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
	pub digests: Mutex<HashMap<String, CachedDigest>>,
	pub media_seen: Mutex<HashSet<String>>,
	pub run_id: Uuid,
	pub repos: Repos,
	pub http: Client,
	pub sentry: Sentry,
	pub mods: Mods,
	library: RwLock<String>,
	tools: Value,
}

impl Agent {
	pub fn new(
		mut config: Config,
		backend: Backend,
		anthropic: Anthropic,
		http: Client,
		run_id: Uuid,
	) -> Self {
		let repos = Repos::new(config.repos_dir.clone(), http.clone());
		let sentry = Sentry::new(
			http.clone(),
			config.sentry.take(),
			config.backend_url.clone(),
		);
		let mods = Mods::new(
			http.clone(),
			config.mods_dir.clone(),
			config.decompiler.clone(),
		);
		Self {
			config,
			backend,
			anthropic,
			keepalive: KeepAlive::default(),
			digests: Mutex::new(HashMap::new()),
			media_seen: Mutex::new(HashSet::new()),
			run_id,
			repos,
			http,
			sentry,
			mods,
			library: RwLock::default(),
			tools: tools::definitions(),
		}
	}

	pub async fn tools(&self) -> Value {
		match self.backend.offered().await {
			Some(offered) => tools::offered(&self.tools, &offered),
			None => self.tools.clone(),
		}
	}

	/// Loop personas skip canned macro replies, which would go out in the stock voice.
	pub fn loop_voice(&self, prompt_version: &str, persona: Option<&str>) -> bool {
		prompt_version != PREVIOUS_PROMPT_VERSION
			&& self
				.config
				.personas
				.get(persona_name(persona))
				.is_some_and(persona::Persona::is_loop)
	}

	pub fn system_blocks(
		&self,
		prompt_version: &str,
		persona: Option<&str>,
		link_approval_timeout_secs: Option<u64>,
	) -> Value {
		let timeout = link_approval_timeout_secs
			.map_or_else(|| self.config.link_approval_timeout.clone(), duration_words);
		let system =
			system_text(prompt_version).replace("{{link_approval_timeout}}", &timeout);
		let name = persona_name(persona);
		let own = self.config.personas.get(name);
		if own.is_none() && !self.config.personas.is_empty() {
			tracing::warn!(
				persona = name,
				"the personas file has no entry for this persona, so it gets the built-in style and no examples"
			);
		}
		let latest = prompt_version != PREVIOUS_PROMPT_VERSION;
		let (rules, style, _) =
			own.map_or((None, "", &[][..]), |persona| persona.voice(latest));
		let rules = rules.unwrap_or(DEFAULT_STYLE);
		let persona = PERSONA
			.trim_end()
			.replace("{{persona_name}}", name)
			.replace("{{persona_style}}", style)
			.replace("{{persona_rules}}", rules.trim_end());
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

	/// Past replies like this message. They change with every message, so they stay
	/// out of the system blocks.
	pub fn examples(
		&self,
		prompt_version: &str,
		persona: Option<&str>,
		query: &str,
	) -> String {
		let latest = prompt_version != PREVIOUS_PROMPT_VERSION;
		self.config.personas.get(persona_name(persona)).map_or_else(
			String::new,
			|persona| {
				persona::render_examples(&persona::similar(
					persona.voice(latest).2,
					query,
				))
			},
		)
	}

	pub async fn report_usage(
		&self,
		turn_id: Option<Uuid>,
		model: Model,
		usage: &Usage,
		key_ref: &str,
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
		let projects = self
			.backend
			.call("support_agent_projects", json!({}))
			.await
			.ok();
		if articles.is_none() && macros.is_none() && projects.is_none() {
			return;
		}
		let fresh = index(articles.as_ref(), macros.as_ref(), projects.as_ref());
		if let Ok(mut library) = self.library.write()
			&& *library != fresh
		{
			tracing::info!(
				bytes = fresh.len(),
				"the project, Knowledgebase and macro index changed"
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

fn persona_name(persona: Option<&str>) -> &str {
	persona
		.map(str::trim)
		.filter(|name| !name.is_empty())
		.unwrap_or(DEFAULT_PERSONA)
}
