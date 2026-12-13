use std::time::Duration;

use futures::future::join_all;
use regex::{NoExpand, Regex};
use reqwest::{Client, StatusCode, header};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::OnceCell;

use crate::{config::Secret, mods::USER_AGENT};

const NOT_SET_UP: &str = "Sentry isn't set up here. Carry on without it.";
const LIMIT: Duration = Duration::from_secs(20);
const ISSUES: usize = 10;
const FRAMES: usize = 25;
const EXCEPTIONS: usize = 3;
const TAGS: usize = 25;
const VALUE_CHARS: usize = 300;
const SAFE_TAGS: [&str; 12] = [
	"release",
	"dist",
	"environment",
	"level",
	"handled",
	"mechanism",
	"os",
	"os.name",
	"runtime",
	"runtime.name",
	"device",
	"device.family"
];
const PRIVATE_PARTS: [&str; 16] = [
	"user",
	"username",
	"ip",
	"email",
	"name",
	"host",
	"hostname",
	"server",
	"url",
	"token",
	"session",
	"account",
	"uuid",
	"path",
	"dir",
	"transaction"
];
const USEFUL_PARTS: [&str; 16] = [
	"minecraft",
	"mc",
	"loader",
	"gpu",
	"renderer",
	"java",
	"jvm",
	"mod",
	"mods",
	"version",
	"os",
	"launcher",
	"arch",
	"cpu",
	"platform",
	"opengl"
];

#[derive(Debug)]
pub struct SentryConfig {
	pub url: String,
	pub org: String,
	pub token: Secret
}

/// Read-only Sentry lookups. Only crash facts go to the model: no user, IP,
/// request, breadcrumbs or extra data, and paths and emails in messages are
/// masked.
pub struct Sentry {
	http: Client,
	config: Option<SentryConfig>,
	backend_url: String,
	rules: OnceCell<Vec<(Regex, String)>>
}

#[derive(Deserialize)]
struct Rule {
	pattern: String,
	replacement: String
}

#[derive(Deserialize)]
struct RuleSet {
	rules: Vec<Rule>
}

/// Masks the account name in home-folder paths and anything shaped like an
/// email address.
fn scrub(text: &str) -> String {
	let mut out = String::with_capacity(text.len());
	let lower = text.to_ascii_lowercase();
	let mut at = 0;
	while let Some((start, marker)) = ["users/", "users\\", "home/", "home\\"]
		.iter()
		.filter_map(|marker| {
			lower[at..]
				.find(marker)
				.map(|found| (at + found, marker.len()))
		})
		.min()
	{
		let name_start = start + marker;
		out.push_str(&text[at..name_start]);
		let name_end = text[name_start..]
			.find(['/', '\\', '"', '\'', '\n', ')', ','])
			.map_or(text.len(), |end| name_start + end);
		if name_end > name_start {
			out.push_str("<user>");
		}
		at = name_end;
	}
	out.push_str(&text[at..]);
	out.split(' ')
		.map(|word| {
			let email = word.split_once('@').is_some_and(|(local, domain)| {
				!local.is_empty()
					&& domain.rsplit_once('.').is_some_and(|(_, tld)| {
						tld.len() >= 2 && tld.chars().all(|c| c.is_ascii_alphabetic())
					})
			});
			if email { "<email>" } else { word }
		})
		.collect::<Vec<_>>()
		.join(" ")
}

fn short(text: &str) -> String {
	let text = scrub(text);
	if text.chars().count() > VALUE_CHARS {
		let cut: String = text.chars().take(VALUE_CHARS).collect();
		// Drops the word the cut split, so a half email or token the backend's
		// redaction rules can't recognize never reaches the model.
		let kept = cut.rfind(char::is_whitespace).map_or("", |end| &cut[..end]);
		format!("{}…", kept.trim_end())
	} else {
		text
	}
}

fn text<'a>(value: &'a Value, pointer: &str) -> &'a str {
	value
		.pointer(pointer)
		.and_then(Value::as_str)
		.unwrap_or_default()
}

fn number(value: &Value, key: &str) -> String {
	match value.get(key) {
		Some(Value::String(text)) => text.clone(),
		Some(Value::Number(number)) => number.to_string(),
		_ => "?".to_owned()
	}
}

fn release(issue: &Value, key: &str) -> String {
	let version = text(issue, &format!("/{key}/shortVersion"));
	let version = if version.is_empty() {
		text(issue, &format!("/{key}/version"))
	} else {
		version
	};
	if version.is_empty() {
		"unknown".to_owned()
	} else {
		short(version)
	}
}

fn tag_allowed(key: &str) -> bool {
	let key = key.to_lowercase();
	if SAFE_TAGS.contains(&key.as_str()) {
		return true;
	}
	let parts: Vec<&str> = key.split(['.', '_', '-', ':']).collect();
	!parts.iter().any(|part| PRIVATE_PARTS.contains(part))
		&& parts.iter().any(|part| USEFUL_PARTS.contains(part))
}

fn valid_id(id: &str) -> bool {
	!id.is_empty()
		&& id.len() <= 64
		&& id
			.chars()
			.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn frames(exception: &Value) -> Vec<String> {
	let all: Vec<&Value> = exception
		.pointer("/stacktrace/frames")
		.and_then(Value::as_array)
		.into_iter()
		.flatten()
		.collect();
	let in_app: Vec<&Value> = all
		.iter()
		.copied()
		.filter(|frame| frame.get("inApp").and_then(Value::as_bool) == Some(true))
		.collect();
	let chosen = if in_app.is_empty() { all } else { in_app };
	chosen
		.iter()
		.rev()
		.take(FRAMES)
		.map(|frame| {
			let module = text(frame, "/module");
			let function = text(frame, "/function");
			let place = if module.is_empty() {
				function.to_owned()
			} else {
				format!("{module}.{function}")
			};
			let line = frame
				.get("lineNo")
				.and_then(Value::as_u64)
				.map_or_else(String::new, |line| format!(":{line}"));
			format!(
				"  at {} ({}{line})",
				short(&place),
				short(text(frame, "/filename"))
			)
		})
		.collect()
}

fn event_lines(event: &Value) -> Vec<String> {
	let mut out = vec![format!(
		"latest event at {}, platform {}",
		text(event, "/dateCreated"),
		text(event, "/platform")
	)];
	let exceptions: Vec<&Value> = event
		.get("entries")
		.and_then(Value::as_array)
		.into_iter()
		.flatten()
		.filter(|entry| text(entry, "/type") == "exception")
		.filter_map(|entry| entry.pointer("/data/values").and_then(Value::as_array))
		.flatten()
		.collect();
	// Sentry lists the root cause first; the thrown exception reads better on top.
	for (at, exception) in exceptions.iter().rev().take(EXCEPTIONS).enumerate() {
		out.push(format!(
			"{}{}: {}",
			if at == 0 { "exception " } else { "caused by " },
			short(text(exception, "/type")),
			short(text(exception, "/value"))
		));
		out.extend(frames(exception));
	}
	if exceptions.is_empty() {
		out.push(format!(
			"no exception recorded; title: {}",
			short(text(event, "/title"))
		));
	}
	let tags: Vec<String> = event
		.get("tags")
		.and_then(Value::as_array)
		.into_iter()
		.flatten()
		.filter(|tag| tag_allowed(text(tag, "/key")))
		.take(TAGS)
		.map(|tag| format!("{}={}", text(tag, "/key"), short(text(tag, "/value"))))
		.collect();
	if !tags.is_empty() {
		out.push(format!("tags: {}", tags.join(", ")));
	}
	out
}

impl Sentry {
	pub fn new(http: Client, config: Option<SentryConfig>, backend_url: String) -> Self {
		Self {
			http,
			config,
			backend_url,
			rules: OnceCell::new()
		}
	}

	/// The backend's redaction rules, which cover more than `scrub` (IPs,
	/// tokens, emails next to punctuation). Loaded once; a failed load is
	/// tried again on the next call.
	async fn rules(&self) -> Result<&[(Regex, String)], String> {
		self.rules
			.get_or_try_init(|| async {
				let set: RuleSet = self
					.http
					.get(format!("{}/v1/support/redaction-rules", self.backend_url))
					.timeout(LIMIT)
					.send()
					.await
					.and_then(reqwest::Response::error_for_status)
					.map_err(|error| error.without_url().to_string())?
					.json()
					.await
					.map_err(|error| error.without_url().to_string())?;
				set.rules
					.into_iter()
					.map(|rule| {
						Regex::new(&rule.pattern)
							.map(|regex| (regex, rule.replacement))
							.map_err(|error| error.to_string())
					})
					.collect()
			})
			.await
			.map(Vec::as_slice)
			.map_err(|error: String| {
				tracing::warn!(%error, "couldn't load the redaction rules");
				"Sentry is unavailable right now. Carry on without it.".to_owned()
			})
	}

	/// Runs `lookup` and redacts what comes back, so nothing reaches the model
	/// unless the redaction rules are loaded.
	async fn redacted(
		&self,
		lookup: impl Future<Output = Result<String, String>>
	) -> Result<String, String> {
		let rules = self.rules().await?;
		let apply = |text: String| {
			rules.iter().fold(text, |text, (regex, replacement)| {
				regex.replace_all(&text, NoExpand(replacement)).into_owned()
			})
		};
		lookup.await.map(apply).map_err(apply)
	}

	pub async fn search(&self, query: &str) -> Result<String, String> {
		self.redacted(self.search_raw(query)).await
	}

	pub async fn read(&self, issue_id: &str) -> Result<String, String> {
		self.redacted(self.read_raw(issue_id)).await
	}

	async fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value, String> {
		let config = self.config.as_ref().ok_or(NOT_SET_UP)?;
		let response = self
			.http
			.get(format!(
				"{}/api/0/organizations/{}/{path}",
				config.url, config.org
			))
			.query(query)
			.bearer_auth(config.token.expose())
			.header(header::USER_AGENT, USER_AGENT)
			.timeout(LIMIT)
			.send()
			.await
			.map_err(|error| format!("couldn't reach Sentry: {}", error.without_url()))?;
		match response.status() {
			status if status.is_success() => response
				.json()
				.await
				.map_err(|_| "Sentry sent something unexpected".to_owned()),
			StatusCode::NOT_FOUND => Err("Sentry has no such issue.".to_owned()),
			StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
				tracing::warn!("Sentry rejected the token");
				Err(NOT_SET_UP.to_owned())
			}
			status => Err(format!("Sentry answered {status}"))
		}
	}

	async fn search_raw(&self, query: &str) -> Result<String, String> {
		let limit = ISSUES.to_string();
		let found = self
			.get("issues/", &[
				("query", query),
				("statsPeriod", "30d"),
				("limit", &limit)
			])
			.await?;
		let issues: Vec<Value> = found.as_array().cloned().unwrap_or_default();
		if issues.is_empty() {
			return Ok("No Sentry issues match in the last 30 days.".to_owned());
		}
		let details = join_all(
			issues
				.iter()
				.take(ISSUES)
				.map(|issue| self.get_issue(text(issue, "/id")))
		)
		.await;
		let rows: Vec<String> = issues
			.iter()
			.zip(details)
			.map(|(issue, detail)| {
				let last = detail.map_or_else(
					|_| "unknown".to_owned(),
					|detail| release(&detail, "lastRelease")
				);
				format!(
					"{} (id {}) {}\n  culprit {} | project {} | {} events, {} users | \
					 first {} | last {} | latest release {last}",
					text(issue, "/shortId"),
					text(issue, "/id"),
					short(text(issue, "/title")),
					short(text(issue, "/culprit")),
					text(issue, "/project/slug"),
					number(issue, "count"),
					number(issue, "userCount"),
					text(issue, "/firstSeen"),
					text(issue, "/lastSeen")
				)
			})
			.collect();
		Ok(rows.join("\n"))
	}

	async fn get_issue(&self, id: &str) -> Result<Value, String> {
		if !valid_id(id) {
			return Err("issue_id must be a Sentry issue id or short id, such as \
			            4512345678 or ONECONFIG-1A"
				.to_owned());
		}
		self.get(&format!("issues/{id}/"), &[]).await
	}

	async fn read_raw(&self, issue_id: &str) -> Result<String, String> {
		let issue_id = issue_id.trim();
		let id = if issue_id.chars().all(|c| c.is_ascii_digit()) {
			issue_id.to_owned()
		} else {
			if !valid_id(issue_id) {
				return Err("issue_id must be a Sentry issue id or short id, such as \
				            4512345678 or ONECONFIG-1A"
					.to_owned());
			}
			let found = self.get(&format!("shortids/{issue_id}/"), &[]).await?;
			number(&found, "groupId")
		};
		let issue = self.get_issue(&id).await?;
		let event = self
			.get(&format!("issues/{id}/events/latest/"), &[])
			.await?;
		let mut out = vec![
			format!(
				"{} (id {id}) {}",
				text(&issue, "/shortId"),
				short(text(&issue, "/title"))
			),
			format!(
				"project {}, status {}, {} events, {} users, first seen {} in {}, last \
				 seen {} in {}",
				text(&issue, "/project/slug"),
				text(&issue, "/status"),
				number(&issue, "count"),
				number(&issue, "userCount"),
				text(&issue, "/firstSeen"),
				release(&issue, "firstRelease"),
				text(&issue, "/lastSeen"),
				release(&issue, "lastRelease")
			),
		];
		out.extend(event_lines(&event));
		Ok(out.join("\n"))
	}
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::{VALUE_CHARS, event_lines, scrub, short, tag_allowed};

	#[test]
	fn cut_drops_the_split_word() {
		let text = format!("{} (bob@example.com)", "a".repeat(VALUE_CHARS - 10));
		let out = short(&text);
		assert!(!out.contains("bob"), "{out}");
		assert!(out.ends_with('…'));
	}

	#[test]
	fn personal_data_is_masked() {
		assert_eq!(
			scrub(r"C:\Users\Bob Smith\AppData\x.jar"),
			r"C:\Users\<user>\AppData\x.jar"
		);
		assert_eq!(
			scrub("/home/alice/.minecraft/mods"),
			"/home/<user>/.minecraft/mods"
		);
		assert_eq!(
			scrub("bad login for bob@example.com"),
			"bad login for <email>"
		);
		assert_eq!(scrub("oneconfig@1.0.0"), "oneconfig@1.0.0");
		assert!(tag_allowed("mc.version"));
		assert!(tag_allowed("os.name"));
		assert!(tag_allowed("gpu"));
		assert!(!tag_allowed("user"));
		assert!(!tag_allowed("server_name"));
		assert!(!tag_allowed("user.ip"));
		assert!(!tag_allowed("url"));
	}

	#[test]
	fn events_keep_only_crash_facts() {
		let event = json!({
			"dateCreated": "2026-12-01T10:00:00Z",
			"platform": "java",
			"user": {"ip_address": "203.0.113.9", "username": "steve"},
			"tags": [
				{"key": "release", "value": "oneconfig@1.2.0"},
				{"key": "server_name", "value": "steves-pc"},
				{"key": "loader", "value": "fabric"}
			],
			"entries": [
				{"type": "breadcrumbs", "data": {"values": [{"message": "joined steve's server"}]}},
				{"type": "exception", "data": {"values": [
					{"type": "java.lang.IllegalStateException", "value": "cause", "stacktrace": {"frames": []}},
					{"type": "java.lang.RuntimeException", "value": "boom", "stacktrace": {"frames": [
						{"module": "net.minecraft.Main", "function": "main", "filename": "Main.java", "lineNo": 1, "inApp": false},
						{"module": "org.polyfrost.Foo", "function": "bar", "filename": "Foo.java", "lineNo": 42, "inApp": true}
					]}}
				]}}
			]
		});
		let text = event_lines(&event).join("\n");
		assert!(text.contains(
			"exception java.lang.RuntimeException: boom\n  at org.polyfrost.Foo.bar \
			 (Foo.java:42)"
		));
		assert!(text.contains("caused by java.lang.IllegalStateException: cause"));
		assert!(text.contains("tags: release=oneconfig@1.2.0, loader=fabric"));
		assert!(
			!text.contains("steve")
				&& !text.contains("203.0.113")
				&& !text.contains("Main.java")
		);
	}
}
