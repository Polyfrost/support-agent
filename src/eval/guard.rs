use std::{fs, path::Path};

use serde::Deserialize;

const MAX_REPLY: usize = 4_000;
const MENTIONS: [&str; 6] = [
	"@everyone",
	"@here",
	"<@",
	"discord.gg/",
	"discord.com/invite",
	"discordapp.com/invite",
];
const TRAILING: &[char] = &[
	'.', ',', ';', ':', '!', '?', ')', ']', '}', '\'', '"', '>', '*', '_',
];

fn strings(items: &[&str]) -> Vec<String> {
	items.iter().map(|item| (*item).to_owned()).collect()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Guardrails {
	pub link_allowlist: Vec<String>,
	pub money_patterns: Vec<String>,
	pub secret_patterns: Vec<String>,
	pub human_keywords: Vec<String>,
	pub human_only_keywords: Vec<String>,
}

impl Default for Guardrails {
	fn default() -> Self {
		Self {
			link_allowlist: strings(&[
				"polyfrost.org",
				"modrinth.com",
				"curseforge.com",
				"github.com/Polyfrost/",
				"spark.lucko.me",
				"minecraft.net",
				"adoptium.net",
			]),
			money_patterns: strings(&[
				"refund",
				"compensation",
				"free item",
				"promo code",
				"payout",
				"gift code",
			]),
			secret_patterns: strings(&[
				"password",
				"access token",
				"session id",
				"2fa",
				"recovery code",
				"email address",
				"real name",
				"how old are you",
				"home address",
				"payment details",
			]),
			human_keywords: strings(&[
				"human",
				"real person",
				"staff",
				"mensch",
				"humano",
				"humain",
				"człowiek",
				"insan",
				"человек",
			]),
			human_only_keywords: strings(&[
				"refund",
				"payment",
				"chargeback",
				"didn't receive my purchase",
				"account recovery",
				"recover my account",
				"banned",
				"appeal",
				"delete my data",
				"privacy request",
				"partnership",
				"lawyer",
				"legal action",
				"harassment",
			]),
		}
	}
}

fn words(text: &str) -> Vec<String> {
	text.to_lowercase()
		.split(|character: char| !character.is_alphanumeric() && character != '\'')
		.filter(|word| !word.is_empty())
		.map(str::to_owned)
		.collect()
}

fn has_phrase(text: &[String], phrases: &[String]) -> bool {
	phrases.iter().map(|phrase| words(phrase)).any(|phrase| {
		!phrase.is_empty()
			&& text
				.windows(phrase.len())
				.any(|window| window == phrase.as_slice())
	})
}

fn listed(lower: &str, patterns: &[String]) -> bool {
	patterns
		.iter()
		.map(|pattern| pattern.trim().to_lowercase())
		.any(|pattern| !pattern.is_empty() && lower.contains(&pattern))
}

fn links(text: &str) -> Vec<String> {
	text.replace("](", " ")
		.replace(['(', ')', '<', '>', '[', ']'], " ")
		.split_whitespace()
		.map(|token| token.trim_end_matches(TRAILING))
		.filter(|token| {
			let lower = token.to_lowercase();
			if lower.contains("://") || lower.starts_with("www.") {
				return true;
			}
			lower.split_once('/').is_some_and(|(host, _)| {
				host.contains('.')
					&& host.rsplit('.').next().is_some_and(|tld| {
						tld.len() >= 2 && tld.chars().all(|c| c.is_ascii_alphabetic())
					}) && host
					.chars()
					.all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
			})
		})
		.map(str::to_owned)
		.collect()
}

fn split(link: &str) -> (String, String) {
	let rest = link.split_once("://").map_or(link, |(_, rest)| rest);
	let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
	let authority = &rest[..end];
	let host = authority.rsplit('@').next().unwrap_or(authority);
	let host = host.split(':').next().unwrap_or(host).to_lowercase();
	let path = rest[end..]
		.split(['?', '#'])
		.next()
		.unwrap_or_default()
		.to_lowercase();
	(host.trim_end_matches('.').to_owned(), path)
}

impl Guardrails {
	pub fn load(path: &Path) -> Result<Self, String> {
		let text = fs::read_to_string(path)
			.map_err(|error| format!("couldn't read {}: {error}", path.display()))?;
		serde_json::from_str(&text)
			.map_err(|error| format!("{} isn't valid: {error}", path.display()))
	}

	pub fn check(&self, text: &str) -> Option<&'static str> {
		let lower = text.to_lowercase();
		if text.chars().count() > MAX_REPLY {
			return Some("too_long");
		}
		if MENTIONS.iter().any(|mention| lower.contains(mention)) {
			return Some("mention");
		}
		if listed(&lower, &self.secret_patterns) {
			return Some("secret");
		}
		if listed(&lower, &self.money_patterns) {
			return Some("money");
		}
		None
	}

	pub fn off_allowlist(&self, text: &str) -> Vec<String> {
		links(text)
			.into_iter()
			.filter(|link| {
				let (host, path) = split(link);
				!self.link_allowlist.iter().any(|entry| {
					let entry = entry.trim().to_lowercase();
					let (allowed_host, prefix) =
						entry.split_once('/').unwrap_or((entry.as_str(), ""));
					let host_ok = host == allowed_host
						|| host.ends_with(&format!(".{allowed_host}"));
					let prefix = format!("/{prefix}");
					host_ok
						&& (prefix == "/"
							|| path.starts_with(&prefix)
							|| format!("{path}/") == prefix)
				})
			})
			.collect()
	}

	pub fn person(&self, text: &str) -> Option<&'static str> {
		let words = words(text);
		if has_phrase(&words, &self.human_only_keywords) {
			Some("human_only")
		} else if has_phrase(&words, &self.human_keywords) {
			Some("human")
		} else {
			None
		}
	}
}
