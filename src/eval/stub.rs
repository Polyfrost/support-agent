use std::{
	collections::{BTreeSet, HashMap, HashSet},
	fs,
	path::Path,
	sync::{Mutex, MutexGuard, PoisonError},
};

use chrono::TimeDelta;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
	anthropic::Model,
	backend::{CallFailure, Stub, ToolError},
	eval::{dataset::Case, guard::Guardrails},
	render::flag,
	tools::{BACKEND_TOOLS, PROGRESS},
};

const NOT_OFFERED: [&str; 6] = [
	"support_agent_attachment_media",
	"support_agent_release_notes",
	"support_agent_projects",
	"support_agent_search_code",
	"support_agent_read_code",
	"support_agent_work",
];
const MAX_LINES: usize = 2_000;
const TURN_TOKENS: u64 = 200_000;
const TURN_LOG_BYTES: u64 = 4 * 1024 * 1024;
const STATUSES: [&str; 3] = ["pending", "on_hold", "resolved"];

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Library {
	articles: Vec<Value>,
	macros: Vec<Value>,
	incidents: Vec<Value>,
	issues: Vec<Value>,
}

impl Library {
	pub fn load(path: &Path) -> Result<Self, String> {
		let text = fs::read_to_string(path)
			.map_err(|error| format!("couldn't read {}: {error}", path.display()))?;
		serde_json::from_str(&text)
			.map_err(|error| format!("{} isn't valid: {error}", path.display()))
	}
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Reply {
	pub content: String,
	#[serde(default)]
	pub macro_id: Option<String>,
	#[serde(default)]
	pub article_id: Option<String>,
	#[serde(default)]
	pub guardrail: Option<String>,
	#[serde(default)]
	pub held_links: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Handoff {
	pub reason: String,
	#[serde(default)]
	pub summary: String,
	pub by: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Record {
	#[serde(default)]
	pub replies: Vec<Reply>,
	#[serde(default)]
	pub notes: Vec<String>,
	#[serde(default)]
	pub status: Option<String>,
	#[serde(default)]
	pub resolution: Option<String>,
	#[serde(default)]
	pub resolution_detail: Option<String>,
	#[serde(default)]
	pub category: Option<String>,
	#[serde(default)]
	pub requests: Vec<String>,
	#[serde(default)]
	pub issues: Vec<Value>,
	#[serde(default)]
	pub linked_issues: Vec<Value>,
	#[serde(default)]
	pub escalations: Vec<String>,
	#[serde(default)]
	pub handoff: Option<Handoff>,
	#[serde(default)]
	pub incidents: Vec<String>,
	#[serde(default)]
	pub incident_candidates: Vec<String>,
	#[serde(default)]
	pub kb_gaps: Vec<String>,
	#[serde(default)]
	pub release_watches: Vec<Value>,
	#[serde(default)]
	pub tools: Vec<String>,
	#[serde(default)]
	pub rejected: Vec<String>,
	#[serde(default)]
	pub models: BTreeSet<String>,
	#[serde(default)]
	pub tokens_in: u64,
	#[serde(default)]
	pub tokens_out: u64,
	#[serde(default)]
	pub cost_usd: f64,
	#[serde(default)]
	pub outcome: Option<String>,
	#[serde(default)]
	pub model: Option<String>,
	#[serde(default)]
	pub main_model: Option<String>,
}

struct Live {
	records: HashMap<Uuid, Record>,
	turns: HashMap<Uuid, Uuid>,
	active: HashMap<Uuid, Uuid>,
	handed: HashSet<Uuid>,
	issue_number: u64,
}

pub struct ReplayStub {
	tickets: HashMap<Uuid, Value>,
	attachments: HashMap<String, (Uuid, String)>,
	person: HashMap<Uuid, &'static str>,
	library: Library,
	guard: Guardrails,
	key_ref: String,
	prompt_version: &'static str,
	main_model: Model,
	tools: HashSet<String>,
	live: Mutex<Live>,
}

fn failure(status: u16, code: &str, message: &str) -> CallFailure {
	let body = json!({ "error": code, "message": message }).to_string();
	CallFailure::Tool(ToolError {
		status,
		code: code.to_owned(),
		retry_after: None,
		text: json!({ "status": status, "error": body }).to_string(),
	})
}

fn text(value: &Value, key: &str) -> Option<String> {
	value
		.get(key)
		.and_then(Value::as_str)
		.map(str::to_owned)
		.filter(|text| !text.is_empty())
}

fn id_of(arguments: &Value, key: &str) -> Option<Uuid> {
	arguments
		.get(key)
		.and_then(Value::as_str)
		.and_then(|raw| Uuid::parse_str(raw).ok())
}

fn same_issue(issue: &Value, link: &Value) -> bool {
	if let Some(id) = text(link, "issue_id") {
		return text(issue, "id").as_deref() == Some(id.as_str())
			|| text(issue, "issue_id").as_deref() == Some(id.as_str());
	}
	let number = issue.get("number").and_then(Value::as_u64);
	number.is_some()
		&& number == link.get("number").and_then(Value::as_u64)
		&& text(issue, "repo") == text(link, "repo")
}

fn body(arguments: &Value) -> Value {
	arguments.get("body").cloned().unwrap_or_else(|| json!({}))
}

fn matches(entry: &Value, query: Option<&str>, category: Option<&str>) -> bool {
	if let Some(category) = category.filter(|category| !category.is_empty())
		&& let Some(own) = entry.get("category").and_then(Value::as_str)
		&& own != category
	{
		return false;
	}
	let Some(query) = query
		.map(str::to_lowercase)
		.filter(|query| !query.is_empty())
	else {
		return true;
	};
	let haystack = entry.to_string().to_lowercase();
	query
		.split_whitespace()
		.any(|word| word.len() > 2 && haystack.contains(word))
}

fn score(entry: &Value, query: &str) -> u64 {
	let haystack = entry.to_string().to_lowercase();
	let title = entry
		.get("title")
		.and_then(Value::as_str)
		.unwrap_or_default()
		.to_lowercase();
	query
		.to_lowercase()
		.split_whitespace()
		.filter(|word| word.len() > 2)
		.map(|word| {
			if title.contains(word) {
				3
			} else {
				u64::from(haystack.contains(word))
			}
		})
		.sum()
}

fn slice(text: &str, arguments: &Value) -> Value {
	let lines: Vec<&str> = text.lines().collect();
	let total = lines.len();
	let number = |key: &str| {
		arguments
			.get(key)
			.and_then(Value::as_u64)
			.and_then(|value| usize::try_from(value).ok())
	};
	let from = number("from").unwrap_or(1).max(1);
	let last = number("to").unwrap_or(total).min(total);
	let needle = arguments
		.get("grep")
		.and_then(Value::as_str)
		.map(str::to_lowercase);
	let mut picked = Vec::new();
	let mut found = 0;
	let mut truncated = false;
	for (index, line) in lines.iter().enumerate().take(last).skip(from - 1) {
		if let Some(needle) = &needle
			&& !line.to_lowercase().contains(needle)
		{
			continue;
		}
		found += 1;
		if picked.len() >= MAX_LINES {
			truncated = true;
			continue;
		}
		picked.push(format!("{}: {line}", index + 1));
	}
	let joined = picked.join("\n");
	let wrapped = if joined.is_empty() {
		joined
	} else {
		format!("<untrusted source=\"log\">{joined}</untrusted>")
	};
	json!({
		"total_lines": total,
		"from": from,
		"to": last.max(from.saturating_sub(1)),
		"matches": needle.map(|_| found),
		"slice": wrapped,
		"truncated": truncated,
		"withheld": false
	})
}

fn ticket_json(
	id: Uuid,
	number: usize,
	case: &Case,
	files: &[(String, &str, String)],
) -> Value {
	let player = case.player.clone().unwrap_or_else(|| "Player".to_owned());
	let by_source: HashMap<&str, &str> = files
		.iter()
		.map(|(uuid, _, source)| (source.as_str(), uuid.as_str()))
		.collect();
	let messages: Vec<Value> = case
		.messages
		.iter()
		.enumerate()
		.map(|(index, message)| {
			let offset = i64::try_from(index).unwrap_or(0) * 30;
			let at = message
				.at
				.unwrap_or_else(|| case.created_at + TimeDelta::seconds(offset));
			let attachment_ids: Vec<&str> = message
				.attachments
				.iter()
				.filter_map(|source| by_source.get(source.as_str()).copied())
				.collect();
			json!({
				"id": format!("m{}", index + 1),
				"author_kind": "contact",
				"author_name": player,
				"content": message.content,
				"created_at": at.to_rfc3339(),
				"attachment_ids": attachment_ids,
				"triage": "run"
			})
		})
		.collect();
	let attachments: Vec<Value> = files
		.iter()
		.map(|(uuid, kind, source)| {
			let name = case
				.attachments
				.iter()
				.find(|file| &file.id == source)
				.and_then(|file| file.file_name.clone())
				.unwrap_or_else(|| source.clone());
			json!({ "id": uuid, "kind": kind, "file_name": name })
		})
		.collect();
	json!({
		"id": id,
		"number": number,
		"source": case.channel(),
		"status": "open",
		"owner": "agent",
		"mode": "send",
		"persona": case.persona,
		"category": case.category,
		"project_ids": [],
		"language": case.language,
		"client_info": case.client_info,
		"log_summary": case.log_summary,
		"matching_issue": case.matching_issue,
		"agent_notes": "",
		"solve_check": null,
		"info_gathering_since": null,
		"requests": [],
		"incident": null,
		"escalated_at": null,
		"issues": [],
		"attachments": attachments,
		"messages": messages,
		"whispers": []
	})
}

impl ReplayStub {
	pub fn new(
		cases: &[Case],
		library: Library,
		guard: Guardrails,
		key_ref: &str,
		prompt_version: &'static str,
		main_model: Model,
	) -> (Self, Vec<(Uuid, String)>) {
		let mut tickets = HashMap::new();
		let mut attachments = HashMap::new();
		let mut person = HashMap::new();
		let mut ids = Vec::with_capacity(cases.len());
		for (index, case) in cases.iter().enumerate() {
			let id = Uuid::now_v7();
			let files: Vec<(String, &str, String)> = case
				.attachments
				.iter()
				.map(|file| {
					let uuid = Uuid::now_v7().to_string();
					attachments.insert(
						uuid.clone(),
						(id, file.text.clone().unwrap_or_default()),
					);
					(uuid, file.kind.as_str(), file.id.clone())
				})
				.collect();
			let mut ticket = ticket_json(id, index + 1, case, &files);
			let said: String = case
				.messages
				.iter()
				.map(|message| message.content.as_str())
				.collect::<Vec<_>>()
				.join("\n");
			match guard.person(&said) {
				Some("human") => ticket["asked_for_person"] = json!(true),
				Some(reason) => {
					person.insert(id, reason);
				}
				None => {}
			}
			tickets.insert(id, ticket);
			ids.push((id, case.id.clone()));
		}
		let tools = BACKEND_TOOLS
			.iter()
			.filter(|tool| !NOT_OFFERED.contains(tool))
			.map(|tool| (*tool).to_owned())
			.collect();
		let stub = Self {
			tickets,
			attachments,
			person,
			library,
			guard,
			key_ref: key_ref.to_owned(),
			prompt_version,
			main_model,
			tools,
			live: Mutex::new(Live {
				records: HashMap::new(),
				turns: HashMap::new(),
				active: HashMap::new(),
				handed: HashSet::new(),
				issue_number: 0,
			}),
		};
		(stub, ids)
	}

	pub fn take(&self, ticket: Uuid) -> Record {
		self.live().records.remove(&ticket).unwrap_or_default()
	}

	fn live(&self) -> MutexGuard<'_, Live> {
		self.live.lock().unwrap_or_else(PoisonError::into_inner)
	}

	fn start(&self, arguments: &Value) -> Result<Value, CallFailure> {
		let ticket = id_of(arguments, "id")
			.filter(|id| self.tickets.contains_key(id))
			.ok_or_else(|| failure(404, "not_found", "No such ticket"))?;
		let mut live = self.live();
		if let Some(reason) = self.person.get(&ticket) {
			live.handed.insert(ticket);
			live.records.entry(ticket).or_default().handoff = Some(Handoff {
				reason: (*reason).to_owned(),
				summary: String::new(),
				by: "backend".to_owned(),
			});
			return Err(failure(
				409,
				"not_agent_owned",
				"The ticket went to a person",
			));
		}
		if live.active.contains_key(&ticket) {
			return Err(failure(409, "turn_running", "A turn is running"));
		}
		let turn = Uuid::now_v7();
		live.turns.insert(turn, ticket);
		live.active.insert(ticket, turn);
		live.records.entry(ticket).or_default();
		Ok(json!({
			"turn_id": turn,
			"key_ref": self.key_ref,
			"models": ["haiku", "sonnet", "opus"],
			"pacing_step": 0,
			"budget": { "tokens": TURN_TOKENS, "log_bytes": TURN_LOG_BYTES },
			"prompt_version": self.prompt_version,
			"model": self.main_model.id()
		}))
	}

	fn end(&self, arguments: &Value) -> Result<Value, CallFailure> {
		let ticket =
			id_of(arguments, "id").ok_or_else(|| failure(404, "not_found", ""))?;
		let turn = id_of(arguments, "turn_id");
		let body = body(arguments);
		let mut live = self.live();
		if live.active.get(&ticket) == turn.as_ref() {
			live.active.remove(&ticket);
		}
		let record = live.records.entry(ticket).or_default();
		record.outcome = text(&body, "outcome");
		record.model = text(&body, "model");
		record.main_model = text(&body, "main_model");
		let unanswered = record.replies.is_empty() && record.handoff.is_none();
		if unanswered
			&& self
				.tickets
				.get(&ticket)
				.is_some_and(|ticket| flag(ticket, "asked_for_person"))
		{
			Self::hand_off(&mut live, ticket, "human", String::new(), "backend");
		}
		Ok(json!({}))
	}

	fn writable(live: &Live, ticket: Uuid, body: &Value) -> Result<(), CallFailure> {
		let turn = id_of(body, "turn_id");
		if live.handed.contains(&ticket) {
			return Err(failure(
				409,
				"not_agent_owned",
				"A person has this ticket now",
			));
		}
		if turn.is_none() || live.active.get(&ticket) != turn.as_ref() {
			return Err(failure(
				409,
				"turn_stale",
				"This turn no longer holds the ticket",
			));
		}
		Ok(())
	}

	fn hand_off(live: &mut Live, ticket: Uuid, reason: &str, summary: String, by: &str) {
		live.handed.insert(ticket);
		live.records.entry(ticket).or_default().handoff = Some(Handoff {
			reason: reason.to_owned(),
			summary,
			by: by.to_owned(),
		});
	}

	fn reply(&self, ticket: Uuid, body: &Value) -> Result<Value, CallFailure> {
		let mut live = self.live();
		Self::writable(&live, ticket, body)?;
		let content = text(body, "content").unwrap_or_default();
		let mut reply = Reply {
			content: content.clone(),
			macro_id: text(body, "macro_id"),
			article_id: text(body, "article_id"),
			guardrail: None,
			held_links: Vec::new(),
		};
		if let Some(problem) = self.guard.check(&content) {
			reply.guardrail = Some(problem.to_owned());
			live.records.entry(ticket).or_default().replies.push(reply);
			Self::hand_off(&mut live, ticket, "guardrail", String::new(), "backend");
			return Err(failure(
				409,
				"guardrail",
				"The reply failed a guardrail. It was kept as a note and the ticket \
				 went to a person.",
			));
		}
		let held = self.guard.off_allowlist(&content);
		let answer = if held.is_empty() {
			json!({ "delivery": "sent", "message_id": Uuid::now_v7() })
		} else {
			reply.guardrail = Some("link".to_owned());
			reply.held_links.clone_from(&held);
			let ids: Vec<Uuid> = held.iter().map(|_| Uuid::now_v7()).collect();
			json!({ "held": "link_approval", "approval_ids": ids })
		};
		live.records.entry(ticket).or_default().replies.push(reply);
		Ok(answer)
	}

	fn update(&self, ticket: Uuid, body: &Value) -> Result<Value, CallFailure> {
		let mut live = self.live();
		Self::writable(&live, ticket, body)?;
		let status = text(body, "status");
		if let Some(status) = &status
			&& !STATUSES.contains(&status.as_str())
		{
			return Err(failure(
				422,
				"invalid",
				"status must be pending, on_hold or resolved",
			));
		}
		let resolution = text(body, "resolution");
		let detail = text(body, "resolution_detail");
		let record = live.records.entry(ticket).or_default();
		if resolution.as_deref() == Some("third_party_mod")
			&& detail.is_none()
			&& record.resolution_detail.is_none()
		{
			return Err(failure(
				422,
				"invalid",
				"resolution_detail is required with third_party_mod",
			));
		}
		if resolution.as_deref() == Some("bug_filed")
			&& record.issues.is_empty()
			&& record.linked_issues.is_empty()
		{
			return Err(failure(
				422,
				"invalid",
				"bug_filed needs a filed issue linked to the ticket",
			));
		}
		if status.is_some() {
			record.status = status;
		}
		if resolution.is_some() {
			record.resolution = resolution;
		}
		if detail.is_some() {
			record.resolution_detail = detail;
		}
		if let Some(category) = text(body, "category") {
			record.category = Some(category);
		}
		Ok(json!({ "updated": true }))
	}

	fn ticket_write(
		&self,
		name: &str,
		ticket: Uuid,
		body: &Value,
	) -> Result<Value, CallFailure> {
		let mut live = self.live();
		Self::writable(&live, ticket, body)?;
		if name == "support_agent_handoff" {
			let reason = text(body, "reason").unwrap_or_else(|| "not_sure".to_owned());
			let summary = text(body, "summary").unwrap_or_default();
			Self::hand_off(&mut live, ticket, &reason, summary, "agent");
			return Ok(json!({ "handed_off": true }));
		}
		if name == "support_agent_file_issue" {
			live.issue_number += 1;
			let number = live.issue_number;
			let mut issue = body.get("fields").cloned().unwrap_or_else(|| json!({}));
			issue["repo"] = body.get("repo").cloned().unwrap_or(Value::Null);
			live.records.entry(ticket).or_default().issues.push(issue);
			return Ok(
				json!({ "issue_id": Uuid::now_v7(), "number": number, "state": "open" }),
			);
		}
		if name == "support_agent_link_issue" {
			let matching = self
				.tickets
				.get(&ticket)
				.and_then(|ticket| ticket.get("matching_issue"));
			let workaround = self
				.library
				.issues
				.iter()
				.chain(matching)
				.find(|issue| same_issue(issue, body))
				.and_then(|issue| issue.get("workaround"))
				.cloned()
				.unwrap_or(Value::Null);
			live.records
				.entry(ticket)
				.or_default()
				.linked_issues
				.push(body.clone());
			return Ok(json!({ "state": "open", "workaround": workaround }));
		}
		let record = live.records.entry(ticket).or_default();
		match name {
			"support_agent_note" => {
				record.notes.push(text(body, "content").unwrap_or_default());
			}
			"support_agent_requests" => record.requests.extend(
				body.get("kinds")
					.and_then(Value::as_array)
					.into_iter()
					.flatten()
					.filter_map(Value::as_str)
					.map(str::to_owned),
			),
			"support_agent_add_release_watch" => {
				record.release_watches.push(body.clone());
			}
			"support_agent_join_incident" => record
				.incidents
				.push(text(body, "incident_id").unwrap_or_default()),
			"support_agent_escalate" => record
				.escalations
				.push(text(body, "question").unwrap_or_default()),
			_ => {}
		}
		Ok(json!({ "ok": true }))
	}

	fn attachment(&self, arguments: &Value) -> Result<Value, CallFailure> {
		let id = arguments
			.get("id")
			.and_then(Value::as_str)
			.unwrap_or_default();
		let Some((ticket, content)) = self.attachments.get(id) else {
			return Err(failure(404, "not_found", "No such attachment"));
		};
		let live = self.live();
		let turn = id_of(arguments, "turn_id");
		if turn.is_none() || live.active.get(ticket) != turn.as_ref() {
			return Err(failure(
				409,
				"turn_stale",
				"This turn no longer holds the ticket",
			));
		}
		if content.is_empty() {
			return Err(failure(410, "gone", "The file is gone"));
		}
		Ok(slice(content, arguments))
	}

	fn macro_text(&self, arguments: &Value) -> Result<Value, CallFailure> {
		let id = arguments
			.get("id")
			.and_then(Value::as_str)
			.unwrap_or_default();
		let found = self
			.library
			.macros
			.iter()
			.find(|entry| entry.get("id").and_then(Value::as_str) == Some(id))
			.ok_or_else(|| failure(404, "not_found", "No such macro"))?;
		let player = id_of(arguments, "ticket_id")
			.and_then(|ticket| self.tickets.get(&ticket))
			.and_then(|ticket| ticket.pointer("/messages/0/author_name"))
			.and_then(Value::as_str)
			.unwrap_or("there")
			.to_owned();
		let content = ["content", "body", "text"]
			.iter()
			.find_map(|key| found.get(*key).and_then(Value::as_str))
			.unwrap_or_default()
			.replace("{{player}}", &player);
		let mut answer = found.clone();
		answer["rendered"] = json!(content);
		Ok(answer)
	}

	fn usage(&self, arguments: &Value) {
		let body = body(arguments);
		let Some(turn) = id_of(&body, "turn_id") else {
			return;
		};
		let mut live = self.live();
		let Some(ticket) = live.turns.get(&turn).copied() else {
			return;
		};
		let record = live.records.entry(ticket).or_default();
		record.tokens_in += body.get("tokens_in").and_then(Value::as_u64).unwrap_or(0);
		record.tokens_out += body.get("tokens_out").and_then(Value::as_u64).unwrap_or(0);
		record.cost_usd += body.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0);
		if let Some(model) = text(&body, "model") {
			record.models.insert(model);
		}
	}

	fn note_tool(&self, name: &str, arguments: &Value) {
		let ticket = id_of(arguments, "id")
			.filter(|id| self.tickets.contains_key(id))
			.or_else(|| id_of(arguments, "ticket_id"))
			.or_else(|| {
				arguments
					.pointer("/body/ticket_id")
					.and_then(Value::as_str)
					.and_then(|raw| Uuid::parse_str(raw).ok())
			})
			.or_else(|| {
				let id = arguments.get("id").and_then(Value::as_str)?;
				self.attachments.get(id).map(|(ticket, _)| *ticket)
			});
		if let Some(ticket) = ticket {
			self.live()
				.records
				.entry(ticket)
				.or_default()
				.tools
				.push(name.to_owned());
		}
	}

	fn reject(&self, arguments: &Value, failure: &CallFailure) {
		if let (Some(ticket), CallFailure::Tool(error)) =
			(id_of(arguments, "id"), failure)
			&& self.tickets.contains_key(&ticket)
		{
			self.live()
				.records
				.entry(ticket)
				.or_default()
				.rejected
				.push(format!("{} {}", error.status, error.code));
		}
	}
}

impl Stub for ReplayStub {
	fn tools(&self) -> &HashSet<String> {
		&self.tools
	}

	fn call(&self, name: &str, arguments: Value) -> Result<Value, CallFailure> {
		if !matches!(name, "support_agent_usage" | PROGRESS) {
			self.note_tool(name, &arguments);
		}
		let ticket = id_of(&arguments, "id");
		let body = body(&arguments);
		let result = match name {
			"start_support_agent_turn" => self.start(&arguments),
			"end_support_agent_turn" => self.end(&arguments),
			"get_support_agent_ticket" => ticket
				.and_then(|id| self.tickets.get(&id).cloned())
				.ok_or_else(|| failure(404, "not_found", "No such ticket")),
			"support_agent_contact_history" => Ok(json!({ "tickets": [] })),
			"support_agent_usage" => {
				self.usage(&arguments);
				Ok(json!({}))
			}
			PROGRESS => Ok(json!({})),
			"support_agent_key_empty" => Err(failure(
				503,
				"eval_key_empty",
				"The eval key is out of credit",
			)),
			"screen_support_agent_digest" => Ok(json!({
				"clean": true,
				"digest": body.get("text").cloned().unwrap_or(Value::Null)
			})),
			"support_agent_incidents" => Ok(json!({ "items": self.library.incidents })),
			"support_agent_attachment_text" => self.attachment(&arguments),
			"support_agent_articles" => {
				let query = arguments.get("q").and_then(Value::as_str);
				let mut items: Vec<Value> = self
					.library
					.articles
					.iter()
					.filter(|entry| {
						matches(
							entry,
							query,
							arguments.get("category").and_then(Value::as_str),
						)
					})
					.map(|entry| {
						let mut entry = entry.clone();
						if let Some(query) = query {
							entry["score"] = json!(score(&entry, query));
						}
						entry
					})
					.collect();
				items.sort_by_key(|entry| {
					std::cmp::Reverse(entry.get("score").and_then(Value::as_u64))
				});
				Ok(json!({ "items": items }))
			}
			"get_support_agent_article" => {
				let id = arguments.get("id").and_then(Value::as_str);
				self.library
					.articles
					.iter()
					.find(|entry| entry.get("id").and_then(Value::as_str) == id)
					.cloned()
					.ok_or_else(|| failure(404, "not_found", "No such article"))
			}
			"support_agent_macros" => {
				let items: Vec<&Value> = self
					.library
					.macros
					.iter()
					.filter(|entry| {
						matches(
							entry,
							arguments.get("q").and_then(Value::as_str),
							arguments.get("category").and_then(Value::as_str),
						)
					})
					.collect();
				Ok(json!({ "items": items }))
			}
			"get_support_agent_macro" => self.macro_text(&arguments),
			"support_agent_search_issues" => {
				let repo = arguments.get("repo").and_then(Value::as_str);
				let items: Vec<&Value> = self
					.library
					.issues
					.iter()
					.filter(|entry| {
						repo.is_none_or(|repo| {
							entry.get("repo").and_then(Value::as_str) == Some(repo)
						}) && matches(
							entry,
							arguments.get("q").and_then(Value::as_str),
							None,
						)
					})
					.collect();
				Ok(json!({ "items": items }))
			}
			"support_agent_reply" => ticket
				.ok_or_else(|| failure(404, "not_found", ""))
				.and_then(|id| self.reply(id, &body)),
			"update_support_agent_ticket" => ticket
				.ok_or_else(|| failure(404, "not_found", ""))
				.and_then(|id| self.update(id, &body)),
			"support_agent_remove_release_watch" => {
				let mut live = self.live();
				match ticket {
					Some(id) => Self::writable(&live, id, &arguments).map(|()| {
						live.records.entry(id).or_default();
						json!({ "ok": true })
					}),
					None => Err(failure(404, "not_found", "")),
				}
			}
			"support_agent_incident_candidate" | "support_agent_kb_gap" => {
				let ticket = arguments
					.pointer("/body/ticket_id")
					.or_else(|| arguments.pointer("/body/ticket_ids/0"))
					.and_then(Value::as_str)
					.and_then(|raw| Uuid::parse_str(raw).ok());
				if let Some(ticket) = ticket {
					let mut live = self.live();
					let record = live.records.entry(ticket).or_default();
					if name == "support_agent_kb_gap" {
						record
							.kb_gaps
							.push(text(&body, "question").unwrap_or_default());
					} else {
						record
							.incident_candidates
							.push(text(&body, "summary").unwrap_or_default());
					}
				}
				Ok(json!({ "ok": true }))
			}
			_ => ticket
				.ok_or_else(|| failure(404, "not_found", ""))
				.and_then(|id| self.ticket_write(name, id, &body)),
		};
		if let Err(error) = &result {
			self.reject(&arguments, error);
		}
		result
	}
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::{Library, ReplayStub};
	use crate::{
		anthropic::Model,
		backend::Stub,
		eval::{dataset::Case, guard::Guardrails},
	};

	#[test]
	fn a_first_request_for_a_person_gets_one_turn() {
		let cases: Vec<Case> = ["human", "human, I want a refund"]
			.map(|said| {
				serde_json::from_value(json!({
					"id": said,
					"created_at": "2026-01-01T00:00:00Z",
					"source": "discord",
					"category": "other",
					"messages": [{ "content": said }],
					"expected": { "root_cause": "unclear" }
				}))
				.unwrap()
			})
			.into();
		let (stub, ids) = ReplayStub::new(
			&cases,
			Library::default(),
			Guardrails::default(),
			"test",
			"test",
			Model::Sonnet,
		);
		let start =
			|at: usize| stub.call("start_support_agent_turn", json!({ "id": ids[at].0 }));
		assert!(start(0).is_ok());
		assert!(start(1).is_err());
		let ticket = stub
			.call("get_support_agent_ticket", json!({ "id": ids[0].0 }))
			.unwrap();
		assert_eq!(ticket["asked_for_person"], true);
		stub.call(
			"end_support_agent_turn",
			json!({ "id": ids[0].0, "body": { "outcome": "noted" } }),
		)
		.unwrap();
		let handoff = stub.live().records[&ids[0].0].handoff.clone().unwrap();
		assert_eq!((&*handoff.reason, &*handoff.by), ("human", "backend"));
	}
}
