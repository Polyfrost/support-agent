use std::{
	collections::{HashMap, HashSet},
	env, fmt, fs,
	path::PathBuf,
	time::Duration,
};

use thiserror::Error;
use uuid::Uuid;

use crate::{
	persona::{self, Persona},
	sentry::SentryConfig,
};

#[derive(Debug, Error)]
pub enum ConfigError {
	#[error("{0} is not set")]
	Missing(&'static str),
	#[error("{0} is not valid: {1}")]
	Invalid(&'static str, String),
}

#[derive(Clone)]
pub struct Secret(String);

impl Secret {
	pub fn new(value: String) -> Self {
		Self(value)
	}

	pub fn expose(&self) -> &str {
		&self.0
	}
}

impl fmt::Debug for Secret {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter.write_str("[hidden]")
	}
}

#[derive(Debug)]
pub struct Config {
	pub backend_url: String,
	pub token: Secret,
	pub keys: HashMap<String, Secret>,
	pub anthropic_url: String,
	pub concurrency: usize,
	pub personas: HashMap<String, Persona>,
	pub link_approval_timeout: String,
	pub opus_effort: String,
	pub keepalive: bool,
	pub work_poll: Duration,
	pub down_poll: Duration,
	pub shutdown_grace: Duration,
	pub tickets: Option<HashSet<Uuid>>,
	pub repos_dir: PathBuf,
	pub mods_dir: PathBuf,
	pub decompiler: Option<PathBuf>,
	pub sentry: Option<SentryConfig>,
}

const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

fn required(name: &'static str) -> Result<String, ConfigError> {
	match env::var(name) {
		Ok(value) if !value.trim().is_empty() => Ok(value.trim().to_owned()),
		_ => Err(ConfigError::Missing(name)),
	}
}

pub fn optional(name: &str) -> Option<String> {
	env::var(name)
		.ok()
		.map(|value| value.trim().to_owned())
		.filter(|value| !value.is_empty())
}

fn tickets() -> Result<Option<HashSet<Uuid>>, ConfigError> {
	let Some(raw) = optional("SUPPORT_AGENT_TICKETS") else {
		return Ok(None);
	};
	raw.split(',')
		.map(str::trim)
		.filter(|id| !id.is_empty())
		.map(|id| {
			Uuid::parse_str(id).map_err(|_| {
				ConfigError::Invalid(
					"SUPPORT_AGENT_TICKETS",
					format!("{id} isn't a ticket id"),
				)
			})
		})
		.collect::<Result<HashSet<_>, _>>()
		.map(Some)
}

pub fn number(name: &'static str, default: u64) -> Result<u64, ConfigError> {
	match optional(name) {
		Some(value) => value.parse().map_err(|_| {
			ConfigError::Invalid(name, "expected a whole number".to_owned())
		}),
		None => Ok(default),
	}
}

pub fn opus_effort() -> Result<String, ConfigError> {
	let effort =
		optional("SUPPORT_AGENT_OPUS_EFFORT").unwrap_or_else(|| "high".to_owned());
	if EFFORTS.contains(&effort.as_str()) {
		Ok(effort)
	} else {
		Err(ConfigError::Invalid(
			"SUPPORT_AGENT_OPUS_EFFORT",
			format!("expected one of {}", EFFORTS.join(", ")),
		))
	}
}

fn parse_keys(raw: &str) -> Result<HashMap<String, Secret>, ConfigError> {
	let mut keys = HashMap::new();
	for pair in raw
		.split(',')
		.map(str::trim)
		.filter(|pair| !pair.is_empty())
	{
		let Some((key_ref, key)) = pair.split_once('=') else {
			return Err(ConfigError::Invalid(
				"SUPPORT_AGENT_KEYS",
				"expected key_ref=key pairs separated by commas".to_owned(),
			));
		};
		let key_ref = key_ref.trim();
		let key = key.trim();
		if key_ref.is_empty() || key.is_empty() {
			return Err(ConfigError::Invalid(
				"SUPPORT_AGENT_KEYS",
				"a key_ref or key is empty".to_owned(),
			));
		}
		if keys
			.insert(key_ref.to_owned(), Secret::new(key.to_owned()))
			.is_some()
		{
			return Err(ConfigError::Invalid(
				"SUPPORT_AGENT_KEYS",
				format!("key_ref {key_ref} appears twice"),
			));
		}
	}
	if keys.is_empty() {
		return Err(ConfigError::Missing("SUPPORT_AGENT_KEYS"));
	}
	Ok(keys)
}

pub fn load_personas() -> HashMap<String, Persona> {
	personas_from(optional("SUPPORT_AGENT_PERSONAS").as_deref())
}

fn personas_from(path: Option<&str>) -> HashMap<String, Persona> {
	let Some(path) = path else {
		return HashMap::new();
	};
	match fs::read_to_string(path)
		.map_err(|error| error.to_string())
		.and_then(|text| persona::parse(&text))
	{
		Ok(personas) => personas,
		Err(error) => {
			tracing::warn!(
				path,
				%error,
				"couldn't load SUPPORT_AGENT_PERSONAS, so every persona gets the built-in style"
			);
			HashMap::new()
		}
	}
}

fn sentry() -> Result<Option<SentryConfig>, ConfigError> {
	let Some(token) = optional("SUPPORT_AGENT_SENTRY_TOKEN") else {
		return Ok(None);
	};
	let org = optional("SUPPORT_AGENT_SENTRY_ORG")
		.ok_or(ConfigError::Missing("SUPPORT_AGENT_SENTRY_ORG"))?;
	if !org
		.chars()
		.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
	{
		return Err(ConfigError::Invalid(
			"SUPPORT_AGENT_SENTRY_ORG",
			"expected an organization slug".to_owned(),
		));
	}
	let url = optional("SUPPORT_AGENT_SENTRY_URL")
		.unwrap_or_else(|| "https://sentry.io".to_owned());
	let url = url
		.trim_end_matches('/')
		.trim_end_matches("/api/0")
		.to_owned();
	Ok(Some(SentryConfig {
		url,
		org,
		token: Secret::new(token),
	}))
}

impl Config {
	pub fn from_env() -> Result<Self, ConfigError> {
		let backend_url = required("SUPPORT_AGENT_BACKEND_URL")?
			.trim_end_matches('/')
			.to_owned();
		let token = Secret::new(required("SUPPORT_AGENT_TOKEN")?);
		let keys = parse_keys(&required("SUPPORT_AGENT_KEYS")?)?;
		let anthropic_url = optional("SUPPORT_AGENT_ANTHROPIC_URL")
			.unwrap_or_else(|| "https://api.anthropic.com".to_owned())
			.trim_end_matches('/')
			.to_owned();
		let concurrency = usize::try_from(number("SUPPORT_AGENT_CONCURRENCY", 4)?)
			.unwrap_or(4)
			.max(1);
		let opus_effort = opus_effort()?;
		let keepalive = match optional("SUPPORT_AGENT_KEEPALIVE").as_deref() {
			None | Some("on") => true,
			Some("off") => false,
			Some(_) => {
				return Err(ConfigError::Invalid(
					"SUPPORT_AGENT_KEEPALIVE",
					"expected on or off".to_owned(),
				));
			}
		};
		Ok(Self {
			backend_url,
			token,
			keys,
			anthropic_url,
			concurrency,
			personas: load_personas(),
			link_approval_timeout: optional("SUPPORT_AGENT_LINK_APPROVAL_TIMEOUT")
				.unwrap_or_else(|| "10 minutes".to_owned()),
			opus_effort,
			keepalive,
			work_poll: Duration::from_secs(
				number("SUPPORT_AGENT_WORK_POLL_SECS", 300)?.max(30),
			),
			down_poll: Duration::from_secs(
				number("SUPPORT_AGENT_DOWN_POLL_SECS", 20)?.max(5),
			),
			shutdown_grace: Duration::from_secs(number(
				"SUPPORT_AGENT_SHUTDOWN_GRACE_SECS",
				60,
			)?),
			tickets: tickets()?,
			repos_dir: PathBuf::from(
				optional("SUPPORT_AGENT_REPOS_DIR").unwrap_or_else(|| "repos".to_owned()),
			),
			mods_dir: PathBuf::from(
				optional("SUPPORT_AGENT_MODS_DIR").unwrap_or_else(|| "mods".to_owned()),
			),
			decompiler: optional("SUPPORT_AGENT_DECOMPILER").map(PathBuf::from),
			sentry: sentry()?,
		})
	}
}

#[cfg(test)]
mod tests {
	use super::personas_from;

	#[test]
	fn bad_personas_file_falls_back_to_defaults() {
		assert!(personas_from(Some("/nonexistent/personas.json")).is_empty());
		let path =
			std::env::temp_dir().join(format!("personas-{}.json", std::process::id()));
		std::fs::write(&path, "{not json").unwrap();
		assert!(personas_from(path.to_str()).is_empty());
		std::fs::remove_file(path).unwrap();
	}
}
