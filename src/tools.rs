use serde_json::{Map, Value, json};
use uuid::Uuid;

pub const USE_OPUS: &str = "use_opus";

pub const BACKEND_TOOLS: &[&str] = &[
	"start_support_agent_turn",
	"end_support_agent_turn",
	"get_support_agent_ticket",
	"support_agent_work",
	"support_agent_contact_history",
	"support_agent_usage",
	"support_agent_key_empty",
	"screen_support_agent_digest",
	"support_agent_incidents",
	"support_agent_attachment_text",
	"support_agent_articles",
	"support_agent_macros",
	"get_support_agent_macro",
	"support_agent_release_notes",
	"support_agent_search_issues",
	"support_agent_search_code",
	"support_agent_read_code",
	"support_agent_reply",
	"support_agent_note",
	"update_support_agent_ticket",
	"support_agent_requests",
	"support_agent_add_release_watch",
	"support_agent_remove_release_watch",
	"support_agent_join_incident",
	"support_agent_escalate",
	"support_agent_file_issue",
	"support_agent_link_issue",
	"support_agent_handoff",
	"support_agent_incident_candidate",
	"support_agent_kb_gap"
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
	Read,
	Write,
	Reply,
	Handoff
}

pub struct Route {
	pub tool: &'static str,
	pub arguments: Value,
	pub kind: Kind
}

fn object(properties: &Value, required: &[&str]) -> Value {
	json!({
		"type": "object",
		"properties": properties,
		"required": required,
		"additionalProperties": false
	})
}

fn tool(name: &str, description: &str, schema: Value) -> Value {
	let mut tool = json!({ "name": name, "description": description });
	tool["input_schema"] = schema;
	tool
}

pub fn definitions() -> Value {
	let request_kinds = json!([
		"latest_log",
		"crash_report",
		"launcher_log",
		"hs_err",
		"spark_profile",
		"screenshot",
		"mod_list"
	]);
	let statuses = json!(["pending", "on_hold", "resolved"]);
	let resolutions = json!([
		"fixed",
		"answered",
		"user_error",
		"third_party_mod",
		"player_setup",
		"self_resolved",
		"bug_filed",
		"not_support",
		"unsupported",
		"wont_fix"
	]);
	json!([
		tool(
			"read_log",
			"Read lines of a log or crash report attached to this ticket. Give a line \
			 range, a search, or both. At most 2,000 lines per call. Every call counts \
			 against the turn's reading budget, so ask for the lines you need, never \
			 the whole file.",
			object(
				&json!({
					"attachment_id": {"type": "string", "description": "The file's id from <attachments>."},
					"from": {"type": "integer", "minimum": 1, "description": "First line, counting from 1."},
					"to": {"type": "integer", "minimum": 1, "description": "Last line."},
					"grep": {"type": "string", "description": "Only return lines containing this text, in any case. Plain text, not a pattern."}
				}),
				&["attachment_id"]
			)
		),
		tool(
			"search_articles",
			"Search the Knowledgebase. Returns the full text of matching fresh \
			 articles. Articles are the agreed answers and win over macros and older \
			 replies.",
			object(
				&json!({
					"q": {"type": "string", "description": "What to look for."},
					"category": {"type": "string", "description": "Optional ticket category to narrow the search."}
				}),
				&["q"]
			)
		),
		tool(
			"list_macros",
			"Search the support macros (saved replies). Returns ids, names and template \
			 text with {{player}}-style blanks. Use read_macro for the text filled in \
			 for this ticket, and send the macro's id as macro_id with reply when you \
			 use it.",
			object(
				&json!({
					"q": {"type": "string", "description": "Words from the macro's name or text."},
					"category": {"type": "string", "description": "Keep macros for this ticket category."}
				}),
				&[]
			)
		),
		tool(
			"read_macro",
			"Read one macro filled in for this ticket, ready to send.",
			object(
				&json!({"macro_id": {"type": "string", "description": "The macro's id from list_macros."}}),
				&["macro_id"]
			)
		),
		tool(
			"release_notes",
			"The last release notes for a project, from its changelog.",
			object(
				&json!({"project_id": {"type": "string", "description": "A project id from the ticket's projects, a project slug or a mod id."}}),
				&["project_id"]
			)
		),
		tool(
			"search_issues",
			"Search open GitHub issues in an allowlisted repo. Returns number, title, \
			 labels and any workaround the team approved for players. Search before \
			 filing a bug.",
			object(
				&json!({
					"repo": {"type": "string", "description": "owner/name, such as Polyfrost/OneConfig."},
					"q": {"type": "string", "description": "Search words."}
				}),
				&["repo", "q"]
			)
		),
		tool(
			"search_code",
			"Search a public Polyfrost repo's code on its default branch, to help find \
			 a root cause.",
			object(
				&json!({
					"repo": {"type": "string", "description": "owner/name."},
					"q": {"type": "string", "description": "Search words or a symbol."}
				}),
				&["repo", "q"]
			)
		),
		tool(
			"read_code",
			"Read lines of a file in a public Polyfrost repo on its default branch.",
			object(
				&json!({
					"repo": {"type": "string", "description": "owner/name."},
					"path": {"type": "string", "description": "Path inside the repo."},
					"from": {"type": "integer", "minimum": 1},
					"to": {"type": "integer", "minimum": 1}
				}),
				&["repo", "path"]
			)
		),
		tool(
			"reply",
			"Send this turn's one public reply to the player. Set macro_id when the \
			 reply uses a macro and article_id when it answers from an article. A reply \
			 with a link off the allowlist waits for staff approval.",
			object(
				&json!({
					"content": {"type": "string", "description": "The reply, at most 4,000 characters."},
					"macro_id": {"type": "string", "description": "The macro this reply uses, if any."},
					"article_id": {"type": "string", "description": "The Knowledgebase article this reply answers from, if any. The player sees it as a card under the reply."}
				}),
				&["content"]
			)
		),
		tool(
			"add_note",
			"Add an internal note to the ticket. Staff see it; the player doesn't.",
			object(&json!({"content": {"type": "string"}}), &["content"])
		),
		tool(
			"update_ticket",
			"Change the ticket's fields: your notes (agent_notes), category, projects, \
			 tags, language, priority (raise only), status and resolution, or a snooze. \
			 Send only the fields you change.",
			object(
				&json!({
					"agent_notes": {"type": "string", "description": "Your notes, at most 40 lines, in English. Replaces the old notes."},
					"category": {"type": "string"},
					"project_ids": {"type": "array", "items": {"type": "string"}},
					"tags": {"type": "array", "items": {"type": "string"}},
					"language": {"type": "string", "description": "en, de, es, fr, pl, pt, tr or ru."},
					"priority": {"type": "integer"},
					"status": {"type": "string", "enum": statuses},
					"resolution": {"type": "string", "enum": resolutions},
					"resolution_detail": {"type": "string", "description": "Needed with third_party_mod: the mod's name."},
					"snoozed_until": {"type": "string", "description": "RFC 3339 time for an on_hold snooze."},
					"snooze_release": {"type": "object", "description": "Snooze until a release reaches the player."}
				}),
				&[]
			)
		),
		tool(
			"request_files",
			"Ask the player for files. The player gets a one-click Send in game and in \
			 the launcher, and the file's location on Discord.",
			object(
				&json!({"kinds": {"type": "array", "items": {"type": "string", "enum": request_kinds}, "minItems": 1}}),
				&["kinds"]
			)
		),
		tool(
			"add_release_watch",
			"Tell the player automatically when a version of a project reaches them.",
			object(
				&json!({
					"project_id": {"type": "string"},
					"mod_id": {"type": "string", "description": "For the OneClient bundles project: the bundled mod."},
					"version": {"type": "string"},
					"message": {"type": "string", "description": "Optional text sent with the release line."}
				}),
				&["project_id", "version"]
			)
		),
		tool(
			"remove_release_watch",
			"Remove a release watch from this ticket.",
			object(&json!({"watch_id": {"type": "string"}}), &["watch_id"])
		),
		tool(
			"join_incident",
			"Join this ticket to an active incident. The backend sends the incident's \
			 message, so don't repeat it.",
			object(&json!({"incident_id": {"type": "string"}}), &[
				"incident_id"
			])
		),
		tool(
			"escalate",
			"Ask a developer one question you need answered before you can help, with \
			 the evidence behind it.",
			object(&json!({"question": {"type": "string"}}), &["question"])
		),
		tool(
			"file_issue",
			"File a bug as a GitHub issue in a project's repo. Issues are public: no \
			 names, IDs, server addresses or chat lines, and quote logs only from the \
			 redacted text. Write in English and describe the problem without proposing \
			 a fix. Filing doesn't resolve the ticket: resolve it as bug_filed with \
			 update_ticket afterwards.",
			object(
				&json!({
					"repo": {"type": "string", "description": "owner/name."},
					"fields": object(
						&json!({
							"title": {"type": "string", "description": "A short title naming the symptom and where it happens."},
							"summary": {"type": "string", "description": "One or two sentences."},
							"steps": {"type": "array", "items": {"type": "string"}, "description": "The steps in order, one per item, or a single \"Unknown; happens on startup\"."},
							"expected": {"type": "string"},
							"actual": {"type": "string"},
							"versions": {"type": "string", "description": "Project, Minecraft, loader, OS, Java, renderer, GPU and launcher versions."},
							"logs": {"type": "string", "description": "Up to 100 lines quoted from the redacted log."},
							"log_attachment_id": {"type": "string", "description": "The log file these lines come from, from <attachments>."},
							"problem_areas": {"type": "string", "description": "Optional rough pointers: a class, feature or mixin."}
						}),
						&["title", "summary", "steps", "expected", "actual", "versions"]
					)
				}),
				&["repo", "fields"]
			)
		),
		tool(
			"link_issue",
			"Link this ticket to an existing issue, by its support issue id or by repo \
			 and number. Returns any workaround the team approved for players.",
			object(
				&json!({
					"issue_id": {"type": "string"},
					"repo": {"type": "string"},
					"number": {"type": "integer"}
				}),
				&[]
			)
		),
		tool(
			"hand_off",
			"Hand the ticket to a person. The summary is the handoff note in English \
			 with Problem, Tried so far, Evidence, Likely cause and Player was told.",
			object(
				&json!({
					"reason": {"type": "string", "description": "A short snake_case reason, such as asked_for_person or not_sure."},
					"summary": {"type": "string"}
				}),
				&["reason", "summary"]
			)
		),
		tool(
			"report_incident_candidate",
			"Tell staff this ticket looks like part of a new incident. You can't create \
			 incidents yourself.",
			object(&json!({"summary": {"type": "string"}}), &["summary"])
		),
		tool(
			"record_kb_gap",
			"Record a question the Knowledgebase and macros didn't answer, so someone \
			 writes the article.",
			object(
				&json!({
					"question": {"type": "string", "description": "The player's question, in English."},
					"topic": {"type": "string", "description": "A few words naming the topic, to group gaps."}
				}),
				&["question"]
			)
		),
		tool(
			USE_OPUS,
			"Move this turn up to Opus before any reply is sent. Only when opus=\"on\" \
			 and two troubleshooting steps didn't work or two turns passed without a \
			 diagnosis.",
			object(&json!({}), &[])
		)
	])
}

fn pick(input: &Value, keys: &[&str]) -> Map<String, Value> {
	keys.iter()
		.filter_map(|key| {
			input
				.get(*key)
				.filter(|value| !value.is_null())
				.map(|value| ((*key).to_owned(), value.clone()))
		})
		.collect()
}

fn with_turn(mut body: Map<String, Value>, turn_id: Uuid) -> Value {
	body.insert("turn_id".to_owned(), json!(turn_id));
	Value::Object(body)
}

fn ticket_write(
	tool: &'static str,
	ticket_id: Uuid,
	turn_id: Uuid,
	body: Map<String, Value>,
	kind: Kind
) -> Route {
	Route {
		tool,
		arguments: json!({ "id": ticket_id, "body": with_turn(body, turn_id) }),
		kind
	}
}

fn read(tool: &'static str, arguments: Map<String, Value>) -> Route {
	Route {
		tool,
		arguments: Value::Object(arguments),
		kind: Kind::Read
	}
}

pub fn route(name: &str, input: &Value, ticket_id: Uuid, turn_id: Uuid) -> Option<Route> {
	Some(match name {
		"read_log" => {
			let mut arguments = pick(input, &["from", "to", "grep"]);
			arguments.insert("id".to_owned(), input.get("attachment_id")?.clone());
			arguments.insert("turn_id".to_owned(), json!(turn_id));
			read("support_agent_attachment_text", arguments)
		}
		"search_articles" =>
			read("support_agent_articles", pick(input, &["q", "category"])),
		"list_macros" => read("support_agent_macros", pick(input, &["q", "category"])),
		"read_macro" => {
			let mut arguments = Map::new();
			arguments.insert("id".to_owned(), input.get("macro_id")?.clone());
			arguments.insert("ticket_id".to_owned(), json!(ticket_id));
			read("get_support_agent_macro", arguments)
		}
		"release_notes" => {
			let mut arguments = Map::new();
			arguments.insert("project".to_owned(), input.get("project_id")?.clone());
			read("support_agent_release_notes", arguments)
		}
		"search_issues" =>
			read("support_agent_search_issues", pick(input, &["repo", "q"])),
		"search_code" => read("support_agent_search_code", pick(input, &["repo", "q"])),
		"read_code" => read(
			"support_agent_read_code",
			pick(input, &["repo", "path", "from", "to"])
		),
		"reply" => ticket_write(
			"support_agent_reply",
			ticket_id,
			turn_id,
			pick(input, &["content", "macro_id", "article_id"]),
			Kind::Reply
		),
		"add_note" => ticket_write(
			"support_agent_note",
			ticket_id,
			turn_id,
			pick(input, &["content"]),
			Kind::Write
		),
		"update_ticket" => ticket_write(
			"update_support_agent_ticket",
			ticket_id,
			turn_id,
			pick(input, &[
				"agent_notes",
				"category",
				"project_ids",
				"tags",
				"language",
				"priority",
				"status",
				"resolution",
				"resolution_detail",
				"snoozed_until",
				"snooze_release"
			]),
			Kind::Write
		),
		"request_files" => ticket_write(
			"support_agent_requests",
			ticket_id,
			turn_id,
			pick(input, &["kinds"]),
			Kind::Write
		),
		"add_release_watch" => ticket_write(
			"support_agent_add_release_watch",
			ticket_id,
			turn_id,
			pick(input, &["project_id", "mod_id", "version", "message"]),
			Kind::Write
		),
		"remove_release_watch" => Route {
			tool: "support_agent_remove_release_watch",
			arguments: json!({
				"id": ticket_id,
				"watch_id": input.get("watch_id")?,
				"turn_id": turn_id
			}),
			kind: Kind::Write
		},
		"join_incident" => ticket_write(
			"support_agent_join_incident",
			ticket_id,
			turn_id,
			pick(input, &["incident_id"]),
			Kind::Write
		),
		"escalate" => ticket_write(
			"support_agent_escalate",
			ticket_id,
			turn_id,
			pick(input, &["question"]),
			Kind::Write
		),
		"file_issue" => ticket_write(
			"support_agent_file_issue",
			ticket_id,
			turn_id,
			pick(input, &["repo", "fields"]),
			Kind::Write
		),
		"link_issue" => ticket_write(
			"support_agent_link_issue",
			ticket_id,
			turn_id,
			pick(input, &["issue_id", "repo", "number"]),
			Kind::Write
		),
		"hand_off" => ticket_write(
			"support_agent_handoff",
			ticket_id,
			turn_id,
			pick(input, &["reason", "summary"]),
			Kind::Handoff
		),
		"report_incident_candidate" => Route {
			tool: "support_agent_incident_candidate",
			arguments: json!({
				"body": { "ticket_ids": [ticket_id], "summary": input.get("summary")? }
			}),
			kind: Kind::Write
		},
		"record_kb_gap" => Route {
			tool: "support_agent_kb_gap",
			arguments: json!({
				"body": {
					"ticket_id": ticket_id,
					"question": input.get("question")?,
					"topic": input.get("topic")
				}
			}),
			kind: Kind::Write
		},
		_ => return None
	})
}
