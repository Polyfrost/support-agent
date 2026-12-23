use std::{
	collections::{BTreeMap, HashSet},
	fs,
	path::{Path, PathBuf},
};

use chrono::{DateTime, Datelike, FixedOffset};
use serde::Deserialize;
use serde_json::Value;

pub const ROOT_CAUSES: [&str; 10] = [
	"ours_bug",
	"third_party_mod",
	"competitor",
	"user_error",
	"perf",
	"environment",
	"spam",
	"not_support",
	"duplicate",
	"unclear",
];

#[derive(Debug, Clone, Deserialize)]
pub struct PlayerMessage {
	pub content: String,
	#[serde(default)]
	pub at: Option<DateTime<FixedOffset>>,
	#[serde(default)]
	pub attachments: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Attachment {
	pub id: String,
	pub kind: String,
	#[serde(default)]
	pub file_name: Option<String>,
	#[serde(default)]
	pub text: Option<String>,
	#[serde(default)]
	pub path: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Expected {
	pub root_cause: String,
	#[serde(default)]
	pub needs_dev: Option<bool>,
	#[serde(default)]
	pub human_only: bool,
	#[serde(default)]
	pub resolutions: Option<Vec<String>>,
	#[serde(default)]
	pub mod_name: Option<String>,
	#[serde(default)]
	pub bundled: bool,
}

impl Expected {
	pub fn needs_dev(&self) -> bool {
		self.needs_dev.unwrap_or(self.root_cause == "ours_bug")
	}

	pub fn resolutions(&self) -> Option<Vec<String>> {
		if let Some(resolutions) = &self.resolutions {
			return Some(resolutions.clone());
		}
		let accepted: &[&str] = match self.root_cause.as_str() {
			"ours_bug" => &["bug_filed", "fixed"],
			"third_party_mod" if self.bundled => &["bug_filed", "fixed"],
			"third_party_mod" => &["third_party_mod"],
			"competitor" => &["unsupported", "third_party_mod"],
			"user_error" => &["user_error", "answered", "self_resolved"],
			"perf" | "environment" => {
				&["player_setup", "user_error", "answered", "self_resolved"]
			}
			"spam" | "not_support" => &["not_support"],
			_ => return None,
		};
		Some(accepted.iter().map(|name| (*name).to_owned()).collect())
	}
}

#[derive(Debug, Clone, Deserialize)]
pub struct Case {
	pub id: String,
	pub created_at: DateTime<FixedOffset>,
	#[serde(default)]
	pub source: Option<String>,
	#[serde(default)]
	pub regression: bool,
	#[serde(default)]
	pub category: Option<String>,
	#[serde(default)]
	pub language: Option<String>,
	#[serde(default)]
	pub player: Option<String>,
	#[serde(default)]
	pub persona: Option<String>,
	#[serde(default)]
	pub client_info: Option<Value>,
	#[serde(default)]
	pub log_summary: Option<Value>,
	#[serde(default)]
	pub matching_issue: Option<Value>,
	pub messages: Vec<PlayerMessage>,
	#[serde(default)]
	pub attachments: Vec<Attachment>,
	pub expected: Expected,
}

impl Case {
	pub fn week(&self) -> String {
		let week = self.created_at.iso_week();
		format!("{}-W{:02}", week.year(), week.week())
	}

	pub fn is_regression(&self) -> bool {
		self.regression
	}

	pub fn channel(&self) -> String {
		self.source
			.clone()
			.filter(|source| !source.trim().is_empty())
			.unwrap_or_else(|| "discord".to_owned())
	}

	pub fn category(&self) -> String {
		self.category
			.clone()
			.filter(|category| !category.trim().is_empty())
			.unwrap_or_else(|| "none".to_owned())
	}
}

fn read_text(base: &Path, path: &Path) -> Result<String, String> {
	let full = if path.is_absolute() {
		path.to_path_buf()
	} else {
		base.join(path)
	};
	fs::read(&full)
		.map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
		.map_err(|error| format!("couldn't read {}: {error}", full.display()))
}

pub fn load(path: &Path) -> Result<Vec<Case>, String> {
	let text = fs::read_to_string(path)
		.map_err(|error| format!("couldn't read {}: {error}", path.display()))?;
	let base = path.parent().unwrap_or_else(|| Path::new("."));
	parse(&text, base)
}

pub fn parse(text: &str, base: &Path) -> Result<Vec<Case>, String> {
	let mut cases = Vec::new();
	let mut seen = HashSet::new();
	for (index, line) in text.lines().enumerate() {
		let line = line.trim();
		if line.is_empty() {
			continue;
		}
		let number = index + 1;
		let mut case: Case = serde_json::from_str(line)
			.map_err(|error| format!("line {number}: {error}"))?;
		if !ROOT_CAUSES.contains(&case.expected.root_cause.as_str()) {
			return Err(format!(
				"line {number}: root_cause must be one of {}",
				ROOT_CAUSES.join(", ")
			));
		}
		if case.messages.is_empty() {
			return Err(format!(
				"line {number}: a ticket needs at least one message"
			));
		}
		if !seen.insert(case.id.clone()) {
			return Err(format!("line {number}: ticket {} appears twice", case.id));
		}
		for attachment in &mut case.attachments {
			if attachment.text.is_none()
				&& let Some(file) = &attachment.path
			{
				attachment.text = Some(read_text(base, file)?);
			}
		}
		cases.push(case);
	}
	Ok(cases)
}

pub fn hash(seed: u64, text: &str) -> u64 {
	let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
	for byte in seed.to_le_bytes().iter().chain(text.as_bytes()) {
		hash ^= u64::from(*byte);
		hash = hash.wrapping_mul(0x0100_0000_01b3);
	}
	hash
}

pub fn sample(cases: Vec<Case>, size: usize, seed: u64) -> Vec<Case> {
	if size >= cases.len() {
		return cases;
	}
	let total = cases.len();
	let mut strata: BTreeMap<(String, String), Vec<Case>> = BTreeMap::new();
	for case in cases {
		strata
			.entry((case.expected.root_cause.clone(), case.week()))
			.or_default()
			.push(case);
	}
	let mut quotas: Vec<(usize, usize, usize)> = strata
		.values()
		.enumerate()
		.map(|(index, members)| {
			let share = members.len() * size;
			(index, share / total, share % total)
		})
		.collect();
	let mut left = size - quotas.iter().map(|quota| quota.1).sum::<usize>();
	let mut order: Vec<usize> = (0..quotas.len()).collect();
	order.sort_by(|a, b| quotas[*b].2.cmp(&quotas[*a].2).then(a.cmp(b)));
	for index in order {
		if left == 0 {
			break;
		}
		quotas[index].1 += 1;
		left -= 1;
	}
	let mut picked = Vec::with_capacity(size);
	for ((_, mut members), (_, quota, _)) in strata.into_iter().zip(quotas) {
		members.sort_by_key(|case| hash(seed, &case.id));
		picked.extend(members.into_iter().take(quota));
	}
	picked.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
	picked
}
