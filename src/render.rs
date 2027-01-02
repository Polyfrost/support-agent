use std::fmt::Write as _;

use chrono::{DateTime, FixedOffset};
use serde_json::Value;

use crate::{
	agent::{ASKED, CHECK_IN, FILING, WHISPER},
	anthropic::Model,
};

const WRAP_OPEN: &str = "<untrusted ";
const WRAP_CLOSE: &str = "</untrusted>";

pub struct Digest {
	pub attachment_id: String,
	pub text: String,
	pub raw: String,
}

pub struct KbArticle {
	pub id: String,
	pub title: String,
	pub category: String,
	pub stale: bool,
	pub body: String,
}

#[derive(Clone)]
pub struct RawSlice {
	pub order: usize,
	pub rank: usize,
	pub label: String,
	pub body: String,
}

pub struct TurnView<'a> {
	pub ticket: &'a Value,
	pub history: Option<&'a Value>,
	pub incidents: Option<&'a Value>,
	pub digests: &'a [Digest],
	pub articles: &'a [KbArticle],
	pub model: Model,
	pub opus_on: bool,
}

pub fn text(value: &Value, key: &str) -> String {
	match value.get(key) {
		Some(Value::String(text)) => text.clone(),
		Some(Value::Null) | None => String::new(),
		Some(other) => other.to_string(),
	}
}

fn or_none(text: String) -> String {
	if text.is_empty() {
		"none".to_owned()
	} else {
		text
	}
}

pub fn unwrap(text: &str) -> &str {
	let trimmed = text.trim();
	if let Some(rest) = trimmed.strip_prefix(WRAP_OPEN)
		&& let Some(start) = rest.find('>')
		&& let Some(inner) = rest[start + 1..].strip_suffix(WRAP_CLOSE)
		&& !inner.contains(WRAP_OPEN)
	{
		return inner;
	}
	trimmed
}

fn attr(text: &str) -> String {
	unwrap(text)
		.chars()
		.map(|character| match character {
			'"' => '\'',
			'<' | '>' | '\n' | '\r' => ' ',
			other => other,
		})
		.collect()
}

pub fn slot(source: &str, text: &str) -> String {
	if text.is_empty() || text.contains(WRAP_OPEN) {
		text.to_owned()
	} else {
		format!("<untrusted source=\"{source}\">{text}{WRAP_CLOSE}")
	}
}

fn escape(text: &str) -> String {
	let mut escaped = String::with_capacity(text.len());
	for character in text.chars() {
		match character {
			'&' => escaped.push_str("&amp;"),
			'<' => escaped.push_str("&lt;"),
			'>' => escaped.push_str("&gt;"),
			other => escaped.push(other),
		}
	}
	escaped
}

pub fn wrap(source: &str, text: &str) -> String {
	format!(
		"<untrusted source=\"{source}\">{}{WRAP_CLOSE}",
		escape(text)
	)
}

pub fn flatten(text: &str) -> String {
	let mut out = String::with_capacity(text.len());
	let mut rest = text;
	while let Some(at) = rest.find(WRAP_OPEN) {
		out.push_str(&rest[..at]);
		rest = &rest[at..];
		rest = rest.find('>').map_or("", |end| &rest[end + 1..]);
	}
	out.push_str(rest);
	out.replace(WRAP_CLOSE, "")
		.replace('<', "&lt;")
		.replace('>', "&gt;")
}

pub fn plain(value: &Value) -> String {
	let mut out = String::new();
	write_plain(value, 0, &mut out);
	out.trim_end().to_owned()
}

fn write_plain(value: &Value, depth: usize, out: &mut String) {
	let indent = "  ".repeat(depth);
	match value {
		Value::Null => {}
		Value::String(text) => {
			let _ = writeln!(out, "{indent}{text}");
		}
		Value::Bool(_) | Value::Number(_) => {
			let _ = writeln!(out, "{indent}{value}");
		}
		Value::Array(items) => {
			for item in items {
				if item.is_object() || item.is_array() {
					let _ = writeln!(out, "{indent}-");
					write_plain(item, depth + 1, out);
				} else {
					let _ = writeln!(out, "{indent}- {}", scalar(item));
				}
			}
		}
		Value::Object(map) => {
			for (key, field) in map {
				match field {
					Value::Null => {}
					Value::Object(_) | Value::Array(_) => {
						let _ = writeln!(out, "{indent}{key}:");
						write_plain(field, depth + 1, out);
					}
					other => {
						let _ = writeln!(out, "{indent}{key}: {}", scalar(other));
					}
				}
			}
		}
	}
}

fn scalar(value: &Value) -> String {
	match value {
		Value::String(text) => text.clone(),
		Value::Null => String::new(),
		other => other.to_string(),
	}
}

pub fn flag(value: &Value, key: &str) -> bool {
	value.get(key).and_then(Value::as_bool) == Some(true)
}

fn items<'a>(value: &'a Value, key: &str) -> &'a [Value] {
	value
		.get(key)
		.and_then(Value::as_array)
		.map_or(&[], Vec::as_slice)
}

fn time(value: &Value) -> Option<DateTime<FixedOffset>> {
	value
		.get("created_at")
		.and_then(Value::as_str)
		.and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
}

fn author(kind: &str) -> &str {
	match kind {
		"contact" => "player",
		other => other,
	}
}

pub fn player_name(ticket: &Value) -> String {
	items(ticket, "messages")
		.iter()
		.filter(|message| text(message, "author_kind") == "contact")
		.map(|message| text(message, "author_name"))
		.find(|name| !name.is_empty())
		.unwrap_or_default()
}

fn issues(ticket: &Value) -> String {
	items(ticket, "issues")
		.iter()
		.map(|issue| {
			let number = text(issue, "number");
			let reference = if number.is_empty() {
				format!("{} draft", attr(&text(issue, "repo")))
			} else {
				format!("{}#{number}", attr(&text(issue, "repo")))
			};
			format!("{reference} {}", text(issue, "state"))
		})
		.collect::<Vec<_>>()
		.join(", ")
}

fn tracked(ticket: &Value) -> String {
	items(ticket, "tracked_issues")
		.iter()
		.map(|issue| {
			let mut line = format!(
				"<issue key=\"{}\" state=\"{}\"",
				attr(&text(issue, "key")),
				attr(&text(issue, "state"))
			);
			let resolution = text(issue, "resolution");
			if !resolution.is_empty() {
				let _ = write!(line, " resolution=\"{}\"", attr(&resolution));
			}
			let detail = text(issue, "resolution_detail");
			if !detail.is_empty() {
				let _ = write!(line, " detail=\"{}\"", attr(&detail));
			}
			if let Some(github) = issue.get("issue").filter(|github| !github.is_null()) {
				let _ = write!(
					line,
					" github=\"{}#{}\"",
					attr(&text(github, "repo")),
					text(github, "number")
				);
			}
			if let Some(release) = issue
				.get("snooze_release")
				.filter(|release| !release.is_null())
			{
				let _ = write!(
					line,
					" release=\"{}\" release_project=\"{}\"",
					attr(&text(release, "version")),
					attr(&text(release, "project_id"))
				);
				let mod_id = text(release, "mod_id");
				if !mod_id.is_empty() {
					let _ = write!(line, " release_mod=\"{}\"", attr(&mod_id));
				}
			}
			let _ = write!(
				line,
				">{}</issue>",
				plain(issue.get("title").unwrap_or(&Value::Null))
			);
			line
		})
		.collect::<Vec<_>>()
		.join("\n")
}

fn projects(ticket: &Value) -> String {
	let named = items(ticket, "projects");
	items(ticket, "project_ids")
		.iter()
		.filter_map(Value::as_str)
		.map(|id| {
			match named
				.iter()
				.find(|project| project.get("id").and_then(Value::as_str) == Some(id))
			{
				Some(project) => format!(
					"<project id=\"{id}\" slug=\"{}\">{}</project>",
					attr(&text(project, "slug")),
					attr(&text(project, "name"))
				),
				None => format!("<project id=\"{id}\"/>"),
			}
		})
		.collect::<Vec<_>>()
		.join("\n")
}

fn release_watches(ticket: &Value) -> String {
	items(ticket, "release_watches")
		.iter()
		.map(|watch| {
			let mod_id = text(watch, "mod_id");
			let mod_id = if mod_id.is_empty() {
				String::new()
			} else {
				format!(" mod=\"{}\"", attr(&mod_id))
			};
			format!(
				"<watch id=\"{}\" project=\"{}\"{mod_id} version=\"{}\"/>",
				text(watch, "id"),
				text(watch, "project_id"),
				attr(&text(watch, "version"))
			)
		})
		.collect::<Vec<_>>()
		.join("\n")
}

/// The player's messages in `latest` that `seen` doesn't have yet.
pub fn messages_since(seen: &Value, latest: &Value) -> String {
	let known: Vec<String> = items(seen, "messages")
		.iter()
		.map(|message| text(message, "id"))
		.collect();
	let new: Vec<&Value> = items(latest, "messages")
		.iter()
		.filter(|message| {
			text(message, "author_kind") == "contact"
				&& !known.contains(&text(message, "id"))
		})
		.collect();
	let mut out: String = new.iter().copied().map(message_line).collect();
	let sent: Vec<&Value> = new
		.iter()
		.flat_map(|message| items(message, "attachment_ids"))
		.collect();
	let files: String = items(latest, "attachments")
		.iter()
		.filter(|file| file.get("id").is_some_and(|id| sent.contains(&id)))
		.map(file_line)
		.collect();
	if !files.is_empty() {
		out.push_str(&files);
		out.push_str("These files were just sent. You get what's in them next turn, so don't ask for them again.\n");
	}
	out
}

fn messages(ticket: &Value) -> impl Iterator<Item = String> {
	items(ticket, "messages").iter().map(message_line)
}

fn message_line(message: &Value) -> String {
	let files = items(message, "attachment_ids")
		.iter()
		.filter_map(Value::as_str)
		.collect::<Vec<_>>()
		.join(",");
	let files = if files.is_empty() {
		String::new()
	} else {
		format!(" files=\"{files}\"")
	};
	format!(
		"<message id=\"{}\" from=\"{}\" at=\"{}\"{files}>{}</message>\n",
		text(message, "id"),
		author(&text(message, "author_kind")),
		text(message, "created_at"),
		slot("ticket", &text(message, "content"))
	)
}

fn whispers(ticket: &Value, out: &mut String) {
	let messages = items(ticket, "messages");
	let to_answer = items(ticket, "whispers_to_answer");
	for whisper in items(ticket, "whispers") {
		let at = time(whisper);
		let after = messages
			.iter()
			.rfind(|message| match (time(message), at) {
				(Some(sent), Some(at)) => sent <= at,
				_ => false,
			})
			.map(|message| text(message, "id"))
			.unwrap_or_default();
		let role =
			if whisper.get("maintainer_note").and_then(Value::as_bool) == Some(true) {
				"maintainer"
			} else {
				"staff"
			};
		let answer = if whisper.get("id").is_some_and(|id| to_answer.contains(id)) {
			" answer=\"yes\""
		} else {
			""
		};
		let _ = writeln!(
			out,
			"<whisper from=\"{}\" role=\"{role}\" after=\"{after}\" \
			 at=\"{}\"{answer}>{}</whisper>",
			attr(&text(whisper, "author_name")),
			text(whisper, "created_at"),
			text(whisper, "content")
		);
	}
}

fn attachments(ticket: &Value, out: &mut String) {
	out.extend(items(ticket, "attachments").iter().map(file_line));
}

fn file_line(file: &Value) -> String {
	let gone = if file.get("gone").and_then(Value::as_bool) == Some(true) {
		" gone=\"yes\""
	} else {
		""
	};
	format!(
		"<file id=\"{}\" kind=\"{}\"{gone}>{}</file>\n",
		text(file, "id"),
		text(file, "kind"),
		slot("ticket", &text(file, "file_name"))
	)
}

fn requests(ticket: &Value) -> String {
	items(ticket, "requests")
		.iter()
		.map(|request| {
			let declined = if text(request, "status") == "declined" {
				", declined by the player"
			} else {
				""
			};
			format!(
				"{} (asked {}{declined})",
				text(request, "kind"),
				text(request, "created_at")
			)
		})
		.collect::<Vec<_>>()
		.join("\n")
}

fn history(history: Option<&Value>) -> String {
	let Some(history) = history else {
		return String::new();
	};
	let past = match history {
		Value::Array(items) => items.as_slice(),
		other => items(other, "tickets"),
	};
	past.iter()
		.map(|ticket| {
			let mut line = format!(
				"#{} {} category={} resolution={} opened={}",
				text(ticket, "number"),
				text(ticket, "status"),
				or_none(text(ticket, "category")),
				or_none(text(ticket, "resolution")),
				text(ticket, "created_at")
			);
			let subject = text(ticket, "subject");
			if !subject.is_empty() {
				let _ = write!(line, ": {}", slot("ticket", &subject));
			}
			line
		})
		.collect::<Vec<_>>()
		.join("\n")
}

fn incident_label(ticket: &Value) -> String {
	match ticket.get("incident") {
		Some(incident) if incident.is_object() => attr(&text(incident, "title")),
		_ => "none".to_owned(),
	}
}

pub struct TurnMessage {
	/// Starts the same every turn and only grows at the end, so Claude's cache can
	/// reuse it: the ticket's opening, then one part per message.
	pub steady: Vec<String>,
	/// Everything that can change between turns.
	pub current: String,
}

impl TurnMessage {
	pub fn text(&self) -> String {
		format!("{}{}", self.steady.concat(), self.current)
	}
}

pub fn turn_message(view: &TurnView<'_>) -> TurnMessage {
	let mut steady = vec![opening(view)];
	steady.extend(messages(view.ticket));
	TurnMessage {
		steady,
		current: current(view),
	}
}

fn opening(view: &TurnView<'_>) -> String {
	let ticket = view.ticket;
	let mut out = String::new();
	let _ = writeln!(
		out,
		"<ticket number=\"{}\" source=\"{}\">",
		text(ticket, "number"),
		text(ticket, "source")
	);
	let _ = writeln!(
		out,
		"<player>{}</player>",
		slot("profile", &player_name(ticket))
	);
	let subject = text(ticket, "subject");
	if !subject.is_empty() {
		let _ = writeln!(out, "<subject>{}</subject>", slot("ticket", &subject));
	}
	let client_info = ticket.get("client_info").map(plain).unwrap_or_default();
	let _ = writeln!(
		out,
		"<client_info>{}</client_info>",
		slot("ticket", &client_info)
	);
	if !view.digests.is_empty() {
		out.push_str("<log_digests>\n");
		for digest in view.digests {
			let _ = writeln!(
				out,
				"<digest file=\"{}\">{}</digest>\n<log_slices \
				 file=\"{}\">{}</log_slices>",
				digest.attachment_id,
				slot("log", &digest.text),
				digest.attachment_id,
				slot("log", &digest.raw)
			);
		}
		out.push_str("</log_digests>\n");
	}
	out.push_str("<messages>\n");
	out
}

fn current(view: &TurnView<'_>) -> String {
	let ticket = view.ticket;
	let solve_check = ticket
		.get("solve_check")
		.filter(|check| !check.is_null())
		.map_or_else(|| "none".to_owned(), |check| or_none(text(check, "choice")));
	let gathering = if ticket
		.get("info_gathering_since")
		.is_some_and(|since| !since.is_null())
	{
		"yes"
	} else {
		"no"
	};
	let escalated = if ticket.get("escalated_at").is_some_and(|at| !at.is_null()) {
		"yes"
	} else {
		"no"
	};
	let asked = if flag(ticket, "asked_for_person") {
		"yes"
	} else {
		"no"
	};
	let linked = match ticket.get("linked").and_then(Value::as_bool) {
		Some(true) => "yes",
		Some(false) => "no",
		None => "unknown",
	};
	let tags = items(ticket, "tags")
		.iter()
		.filter_map(Value::as_str)
		.map(attr)
		.collect::<Vec<_>>()
		.join(",");
	let mut out = String::new();
	let _ = writeln!(
		out,
		"</messages>\n<state mode=\"{}\" linked=\"{linked}\" \
		 language=\"{}\" category=\"{}\" priority=\"{}\" tags=\"{tags}\" status=\"{}\" \
		 owner=\"{}\" solve_check=\"{solve_check}\" info_gathering=\"{gathering}\" \
		 asked_for_person=\"{asked}\" incident=\"{}\" escalated=\"{escalated}\" issues=\"{}\" model=\"{}\" \
		 opus=\"{}\"/>",
		or_none(attr(&text(ticket, "mode"))),
		or_none(attr(&text(ticket, "language"))),
		or_none(attr(&text(ticket, "category"))),
		text(ticket, "priority"),
		text(ticket, "status"),
		text(ticket, "owner"),
		incident_label(ticket),
		issues(ticket),
		view.model.tier(),
		if view.opus_on { "on" } else { "off" }
	);
	let _ = writeln!(out, "<projects>\n{}\n</projects>", projects(ticket));
	if let Some(finding) = ticket
		.get("audit_finding")
		.filter(|finding| !finding.is_null())
	{
		let _ = writeln!(out, "<audit>{}</audit>", plain(finding));
	}
	if let Some(wake) = ticket.get("wake").and_then(Value::as_str) {
		let _ = writeln!(out, "<wake>{}</wake>", attr(wake));
	}
	let _ = writeln!(
		out,
		"<tracked_issues>\n{}\n</tracked_issues>",
		tracked(ticket)
	);
	let _ = writeln!(out, "<notes>{}</notes>", text(ticket, "agent_notes"));
	let log_summary = ticket.get("log_summary").map(plain).unwrap_or_default();
	let _ = writeln!(
		out,
		"<log_summary>{}</log_summary>",
		slot("log", &log_summary)
	);
	if let Some(issue) = ticket
		.get("matching_issue")
		.filter(|issue| issue.is_object())
	{
		let signatures = items(issue, "signatures")
			.iter()
			.filter_map(Value::as_str)
			.collect::<Vec<_>>()
			.join(",");
		let fingerprint = text(issue, "fingerprint");
		let fingerprint = if fingerprint.is_empty() {
			String::new()
		} else {
			format!(" fingerprint=\"{}\"", attr(&fingerprint))
		};
		let _ = writeln!(
			out,
			"<matching_issue repo=\"{}\" number=\"{}\" state=\"{}\" \
			 signatures=\"{}\"{fingerprint}>\n<title>{}</title>",
			attr(&text(issue, "repo")),
			text(issue, "number"),
			text(issue, "state"),
			attr(&signatures),
			slot("github", &text(issue, "title"))
		);
		let workaround = text(issue, "workaround");
		let workaround = workaround.trim();
		if !workaround.is_empty() {
			let _ = writeln!(
				out,
				"<workaround>{}</workaround>",
				slot("staff", workaround)
			);
		}
		out.push_str("</matching_issue>\n");
	}
	out.push_str("<attachments>\n");
	attachments(ticket, &mut out);
	out.push_str("</attachments>\n");
	let _ = writeln!(out, "<open_requests>{}</open_requests>", requests(ticket));
	let _ = writeln!(
		out,
		"<release_watches>\n{}\n</release_watches>",
		release_watches(ticket)
	);
	let _ = writeln!(out, "<history>{}</history>", history(view.history));
	out.push_str("<whispers>\n");
	whispers(ticket, &mut out);
	out.push_str("</whispers>\n");
	let answers = items(ticket, "whisper_answers");
	if !answers.is_empty() {
		out.push_str("<whisper_answers>\n");
		for answer in answers {
			let _ = writeln!(
				out,
				"<answer at=\"{}\">{}</answer>",
				text(answer, "created_at"),
				slot("ticket", &text(answer, "content"))
			);
		}
		out.push_str("</whisper_answers>\n");
	}
	out.push_str("</ticket>\n");
	if !view.articles.is_empty() {
		out.push_str("<kb_articles>\n");
		for article in view.articles {
			let stale = if article.stale { " stale=\"yes\"" } else { "" };
			let _ = writeln!(
				out,
				"<article id=\"{}\" title=\"{}\" category=\"{}\"{stale}>\n{}\n</article>",
				attr(&article.id),
				attr(&article.title),
				attr(&article.category),
				article.body.trim()
			);
		}
		out.push_str("</kb_articles>\n");
	}
	let incidents = view.incidents.map(plain).unwrap_or_default();
	let _ = write!(out, "<active_incidents>{incidents}</active_incidents>");
	let whisper_only = flag(ticket, "whisper_only");
	if flag(ticket, "asked_for_person") && !whisper_only {
		let _ = write!(
			out,
			"\n<asked_for_person>\n{}\n</asked_for_person>",
			ASKED.trim_end()
		);
	}
	if let Some(replies) = ticket.get("reply_check_in").and_then(Value::as_u64)
		&& !flag(ticket, "filing_only")
		&& !whisper_only
	{
		let _ = write!(
			out,
			"\n<reply_check_in>\n{}\n</reply_check_in>",
			CHECK_IN
				.trim_end()
				.replace("{{replies}}", &replies.to_string())
		);
	}
	if flag(ticket, "filing_only") {
		let _ = write!(
			out,
			"\n<filing_only>\n{}\n</filing_only>",
			FILING.trim_end()
		);
	}
	if whisper_only {
		let _ = write!(
			out,
			"\n<whisper_only>\n{}\n</whisper_only>",
			WHISPER.trim_end()
		);
	}
	out
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::{TurnView, flatten, slot, turn_message};
	use crate::anthropic::Model;

	#[test]
	fn the_subject_shows_only_when_the_backend_sends_one() {
		let shown = |ticket| {
			turn_message(&TurnView {
				ticket: &ticket,
				history: None,
				incidents: None,
				digests: &[],
				articles: &[],
				model: Model::Sonnet,
				opus_on: false,
			})
			.text()
		};
		assert!(shown(json!({ "subject": "hello" })).contains(
			"<subject><untrusted source=\"ticket\">hello</untrusted></subject>"
		));
		assert!(!shown(json!({})).contains("<subject>"));
		assert!(!shown(json!({ "subject": null })).contains("<subject>"));
	}

	#[test]
	fn a_long_ticket_asks_the_agent_whether_to_go_on() {
		let shown = |ticket| {
			turn_message(&TurnView {
				ticket: &ticket,
				history: None,
				incidents: None,
				digests: &[],
				articles: &[],
				model: Model::Sonnet,
				opus_on: false,
			})
			.current
		};
		assert!(
			shown(json!({ "reply_check_in": 12 })).contains("You have sent 12 replies")
		);
		for ticket in [
			json!({}),
			json!({ "reply_check_in": null }),
			json!({ "reply_check_in": 12, "filing_only": true }),
		] {
			assert!(!shown(ticket).contains("<reply_check_in>"));
		}
	}

	#[test]
	fn a_new_message_leaves_the_earlier_parts_as_they_were() {
		let steady = |ticket| {
			turn_message(&TurnView {
				ticket: &ticket,
				history: None,
				incidents: None,
				digests: &[],
				articles: &[],
				model: Model::Sonnet,
				opus_on: false,
			})
			.steady
		};
		let first = json!({ "id": "1", "content": "it crashes" });
		let before = steady(json!({
			"number": 7, "status": "open", "messages": [first]
		}));
		let after = steady(json!({
			"number": 7, "status": "pending", "wake": "message", "agent_notes": "asked",
			"messages": [first, { "id": "2", "content": "any news" }]
		}));
		assert_eq!(after.len(), before.len() + 1);
		assert_eq!(after[..before.len()], before);
	}

	#[test]
	fn flattened_slices_stay_marked_when_cut() {
		let slices = concat!(
			"=== lines 1 to 2 ===\n<untrusted source=\"log\">a \
			 &lt;b&gt;\nc</untrusted>\n",
			"=== tail ===\n<untrusted source=\"log\">x</untrusted>> <untrusted y"
		);
		let flat = flatten(slices);
		assert_eq!(
			flat,
			"=== lines 1 to 2 ===\na &lt;b&gt;\nc\n=== tail ===\nx&gt; "
		);
		let cut = &flat[..flat.len() / 2];
		assert_eq!(
			slot("log", cut),
			format!("<untrusted source=\"log\">{cut}</untrusted>")
		);
	}

	#[test]
	fn the_ticket_says_when_a_person_was_asked_for_or_only_filing_is_left() {
		let shown = |ticket| {
			let message = turn_message(&TurnView {
				ticket: &ticket,
				history: None,
				incidents: None,
				digests: &[],
				articles: &[],
				model: Model::Sonnet,
				opus_on: false,
			});
			assert!(!message.steady.concat().contains("filing_only"));
			message.current
		};
		let plain = shown(json!({}));
		assert!(plain.contains("asked_for_person=\"no\""));
		assert!(!plain.contains("<asked_for_person>"));
		assert!(!plain.contains("filing_only"));
		let asked = shown(json!({ "asked_for_person": true, "filing_only": false }));
		assert!(asked.contains("asked_for_person=\"yes\""));
		assert!(asked.contains("<asked_for_person>\nThe player asked"));
		assert!(!asked.contains("filing_only"));
		let filing = shown(json!({ "filing_only": true }));
		assert!(filing.contains("<filing_only>\nStaff have this ticket"));
	}

	#[test]
	fn a_whisper_turn_marks_the_whispers_it_answers() {
		let ticket = json!({
			"whisper_only": true,
			"asked_for_person": true,
			"whispers": [
				{ "id": 1, "content": "older" },
				{ "id": 2, "content": "newer" }
			],
			"whispers_to_answer": [2],
			"whisper_answers": [{ "content": "it was ours" }]
		});
		let shown = turn_message(&TurnView {
			ticket: &ticket,
			history: None,
			incidents: None,
			digests: &[],
			articles: &[],
			model: Model::Sonnet,
			opus_on: false,
		})
		.current;
		assert!(shown.contains("at=\"\">older</whisper>"));
		assert!(shown.contains("at=\"\" answer=\"yes\">newer</whisper>"));
		assert!(shown.contains("it was ours"));
		assert!(shown.contains("<whisper_only>\nStaff have this ticket"));
		assert!(!shown.contains("<asked_for_person>"));
	}
}
