use std::collections::HashSet;

use serde_json::{Map, Value, json};
use uuid::Uuid;

const BROKEN_PROMISE: &str = "Only on the daily check (a <wake> that lists only audit): what we owed the \
	 player and didn't do, such as an unanswered message or a promised update. Without \
	 it, nothing goes to the player on the daily check.";
pub const USE_OPUS: &str = "use_opus";
pub const PROGRESS: &str = "support_agent_progress";

pub const LOCAL_TOOLS: &[&str] = &[
	"search_code",
	"find_files",
	"read_code",
	"read_spark",
	"search_sentry",
	"read_sentry_issue",
	"search_mods",
	"inspect_mod",
	"read_mod_file",
	"decompile_class",
];

pub const BACKEND_TOOLS: &[&str] = &[
	"start_support_agent_turn",
	"end_support_agent_turn",
	"get_support_agent_ticket",
	"support_agent_work",
	"support_agent_contact_history",
	"support_agent_usage",
	PROGRESS,
	"support_agent_key_empty",
	"screen_support_agent_digest",
	"support_agent_incidents",
	"support_agent_attachment_text",
	"support_agent_attachment_media",
	"support_agent_articles",
	"get_support_agent_article",
	"support_agent_macros",
	"get_support_agent_macro",
	"support_agent_release_notes",
	"support_agent_projects",
	"support_agent_search_issues",
	"support_agent_issues",
	"support_agent_findings",
	"support_agent_write_findings",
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
	"support_agent_open_ticket",
	"support_agent_handoff",
	"support_agent_incident_candidate",
	"support_agent_kb_gap",
];

const ROUTED: &[(&str, &str)] = &[
	("read_log", "support_agent_attachment_text"),
	("search_articles", "support_agent_articles"),
	("read_article", "get_support_agent_article"),
	("list_macros", "support_agent_macros"),
	("read_macro", "get_support_agent_macro"),
	("release_notes", "support_agent_release_notes"),
	("search_issues", "support_agent_search_issues"),
	("track_issues", "support_agent_issues"),
	("search_findings", "support_agent_findings"),
	("read_findings", "support_agent_findings"),
	("write_findings", "support_agent_write_findings"),
	("reply", "support_agent_reply"),
	("add_note", "support_agent_note"),
	("update_ticket", "update_support_agent_ticket"),
	("request_files", "support_agent_requests"),
	("add_release_watch", "support_agent_add_release_watch"),
	("remove_release_watch", "support_agent_remove_release_watch"),
	("join_incident", "support_agent_join_incident"),
	("escalate", "support_agent_escalate"),
	("file_issue", "support_agent_file_issue"),
	("link_issue", "support_agent_link_issue"),
	("open_ticket", "support_agent_open_ticket"),
	("hand_off", "support_agent_handoff"),
	(
		"report_incident_candidate",
		"support_agent_incident_candidate",
	),
	("record_kb_gap", "support_agent_kb_gap"),
];

/// What a turn may do when staff have the ticket and only the bug is left to file.
const FILING_TOOLS: &[&str] = &[
	"read_log",
	"search_articles",
	"read_article",
	"release_notes",
	"search_issues",
	"search_findings",
	"read_findings",
	"write_findings",
	"add_note",
	"file_issue",
	"link_issue",
];

pub fn allowed_when_filing(name: &str) -> bool {
	FILING_TOOLS.contains(&name) || LOCAL_TOOLS.contains(&name)
}

/// What a turn may do when it only answers a staff whisper: look things up and
/// post the answer as a note.
const WHISPER_TOOLS: &[&str] = &[
	"read_log",
	"search_articles",
	"read_article",
	"release_notes",
	"search_issues",
	"search_findings",
	"read_findings",
	"add_note",
];

pub fn allowed_when_whispering(name: &str) -> bool {
	WHISPER_TOOLS.contains(&name) || LOCAL_TOOLS.contains(&name)
}

pub fn only(mut offered: Value, allowed: fn(&str) -> bool) -> Value {
	if let Some(all) = offered.as_array_mut() {
		all.retain(|tool| tool["name"].as_str().is_some_and(allowed));
	}
	offered
}

pub fn offered(definitions: &Value, backend: &HashSet<String>) -> Value {
	let Some(all) = definitions.as_array() else {
		return definitions.clone();
	};
	Value::Array(
		all.iter()
			.filter(|tool| {
				let name = tool.get("name").and_then(Value::as_str).unwrap_or_default();
				ROUTED
					.iter()
					.find(|(model, _)| *model == name)
					.is_none_or(|(_, route)| backend.contains(*route))
			})
			.cloned()
			.collect(),
	)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
	Read,
	Write,
	Reply,
	Handoff,
}

pub struct Route {
	pub tool: &'static str,
	pub arguments: Value,
	pub kind: Kind,
}

fn object(properties: &Value, required: &[&str]) -> Value {
	json!({
		"type": "object",
		"properties": properties,
		"required": required,
		"additionalProperties": false
	})
}

fn jar_fields(extra: &Value) -> Value {
	let mut fields = json!({
		"mod": {"type": "string", "description": "A Modrinth project slug or id, or a cdn.modrinth.com or GitHub release download link."},
		"mc_version": {"type": "string", "description": "The player's Minecraft version, such as 1.21.4."},
		"loader": {"type": "string", "description": "fabric, quilt, forge or neoforge."},
		"version": {"type": "string", "description": "The mod's version number from the player's log. Leave out for the newest."}
	});
	if let (Some(fields), Some(extra)) = (fields.as_object_mut(), extra.as_object()) {
		fields.extend(extra.clone());
	}
	fields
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
			 range, a search, or both. At most 2,000 lines per call. Use it whenever \
			 the digest and slices don't settle the cause: the lines around an error, \
			 the mod list, mixin warnings before a crash. Every call counts against the \
			 turn's reading budget, so prefer a range or search over the whole file.",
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
			"Search the Knowledgebase by words from the problem. Returns the best \
			 matches with the start of their text; read_article gives the whole \
			 article. Articles are the agreed answers and win over macros and older \
			 replies. stale=true means the article wasn't checked recently, so check \
			 anything version-specific in it.",
			object(
				&json!({
					"q": {"type": "string", "description": "What to look for."},
					"category": {"type": "string", "description": "Optional ticket category to narrow the search."}
				}),
				&["q"]
			)
		),
		tool(
			"read_article",
			"Read one Knowledgebase article's whole text by its id, from the \
			 Knowledgebase index, <kb_articles> or search_articles.",
			object(
				&json!({"article_id": {"type": "string", "description": "The article's id."}}),
				&["article_id"]
			)
		),
		tool(
			"list_macros",
			"Search the support macros (saved replies). Returns ids, names and template \
			 text with {{player}}-style blanks. Use read_macro for the text filled in \
			 for this ticket, and send the macro's id as macro_id with reply when you \
			 use it. images is how many pictures staff send with it. Your reply goes \
			 without them, so never point at a picture: say what to do in words, and \
			 don't use the macro if its text makes no sense without them.",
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
			"Read one macro filled in for this ticket. Ready to send, unless images is \
			 above 0: those pictures don't go with your reply.",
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
			 labels and any workaround the team approved for players, plus the open \
			 pull requests that match. Search before filing a bug.",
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
			"Search any public GitHub repo's code on its default branch: Polyfrost \
			 mods, their dependencies, other mods in the player's log, loaders. \
			 Case-insensitive, plain text. Use it to check a stack frame or a setting \
			 against the source.",
			object(
				&json!({
					"repo": {"type": "string", "description": "owner/name, such as Polyfrost/OneConfig or CaffeineMC/sodium."},
					"q": {"type": "string", "description": "Text or a symbol to find."},
					"path": {"type": "string", "description": "Only search under this path or glob, such as src/main or *.java."}
				}),
				&["repo", "q"]
			)
		),
		tool(
			"find_files",
			"List files in a public GitHub repo whose path contains some text, such as \
			 a class name.",
			object(
				&json!({
					"repo": {"type": "string", "description": "owner/name."},
					"name": {"type": "string", "description": "Part of the file path."}
				}),
				&["repo", "name"]
			)
		),
		tool(
			"read_code",
			"Read lines of a file in a public GitHub repo on its default branch, at \
			 most 500 lines a call.",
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
			"read_spark",
			"Analyse a spark profiler link (spark.lucko.me, spark-usercontent.lucko.me, \
			 or bytebin.lucko.me) or a .sparkprofile file on this ticket. Use it on any \
			 FPS, lag, stutter or TPS ticket that has one, before asking for anything \
			 else. Give url or attachment_id. Returns the platform, \
			 mods, system and JVM flags, the render or server thread's top frames, cost \
			 per mod, render passes, whether the capture was taken in the main menu or \
			 lobby instead of in a world, and known problems such as a mod's \
			 optimisation turned off by another mod (PASS-THROUGH). The figures are \
			 evidence for you, not text to paste to the player.",
			object(
				&json!({
					"url": {"type": "string", "description": "The spark link, such as https://spark.lucko.me/AbCd1234."},
					"attachment_id": {"type": "string", "description": "The id of a .sparkprofile file from <attachments>."}
				}),
				&[]
			)
		),
		tool(
			"search_sentry",
			"Search Polyfrost's Sentry crash reports from the last 30 days. Use it on a \
			 crash before asking the player for logs: an exception class, a mod id or a \
			 message often finds the same crash with its affected versions. Returns up \
			 to 10 issues with counts, first and last seen and the latest release.",
			object(
				&json!({"query": {"type": "string", "description": "Sentry search text, such as an exception class, a mod id or words from the message."}}),
				&["query"]
			)
		),
		tool(
			"read_sentry_issue",
			"Read one Sentry issue's latest event: the exception, the in-app stack \
			 frames, version tags and the first and last release it was seen in.",
			object(
				&json!({"issue_id": {"type": "string", "description": "The issue id or short id from search_sentry, such as ONECONFIG-1A."}}),
				&["issue_id"]
			)
		),
		tool(
			"search_mods",
			"Search Modrinth for mods, shaders and packs by name or by what they do. \
			 Returns each one's slug, title, author, downloads, type, loaders and \
			 description. Use it when the player names a mod you don't know, or asks \
			 for something a mod could do. Every word has to match, so use one or two \
			 key words and leave out \"mod\" and \"the\". Different mods often share a \
			 name, so give the player's Minecraft version when you know it.",
			object(
				&json!({
					"q": {"type": "string", "maxLength": 80, "description": "The mod's name, or one or two key words for what it does, such as bedwars tab. Nothing about the player."},
					"mc_version": {"type": "string", "description": "The player's Minecraft version, such as 1.21.4."},
					"loader": {"type": "string", "description": "fabric, quilt, forge, neoforge or ornithe."}
				}),
				&["q"]
			)
		),
		tool(
			"inspect_mod",
			"Download a third-party mod's jar and list what's inside: its metadata \
			 file, entrypoints, mixin configs with their mixin classes, bundled jars \
			 and its biggest packages. Use it to check a crash or conflict against the \
			 mod's real code. The answer names the mod's public \
			 GitHub repo when it has one: read that with search_code, find_files and \
			 read_code first. Otherwise use read_mod_file and decompile_class with the \
			 same mod fields.",
			object(&jar_fields(&json!({})), &["mod"])
		),
		tool(
			"read_mod_file",
			"Read a text file inside a mod's jar, such as a mixin config or \
			 fabric.mod.json, at most 500 lines a call.",
			object(
				&jar_fields(&json!({
					"path": {"type": "string", "description": "Path inside the jar, as inspect_mod lists it."},
					"from": {"type": "integer", "minimum": 1, "description": "First line, counting from 1."}
				})),
				&["mod", "path"]
			)
		),
		tool(
			"decompile_class",
			"Decompile one class from a mod's jar, such as a mixin from inspect_mod, to \
			 read what it really does. At most 600 lines, which uses up a lot of the \
			 reading budget. Only for a mod with no public source on GitHub, or when \
			 the repo doesn't have the player's version.",
			object(
				&jar_fields(&json!({
					"class": {"type": "string", "description": "The class name, such as com.example.mixin.FooMixin."}
				})),
				&["mod", "class"]
			)
		),
		tool(
			"search_findings",
			"Search findings shared across tickets: what was already learned about a \
			 bug, crash or issue key (cause, logs seen, what worked, what did not). \
			 Check before digging into a crash or filing a bug.",
			object(
				&json!({
					"q": {"type": "string", "description": "Words, a crash signature, or an issue key such as Polyfrost/OneConfig#123."}
				}),
				&["q"]
			)
		),
		tool(
			"read_findings",
			"Read the full findings for one key.",
			object(
				&json!({
					"key": {"type": "string", "description": "The key, such as Polyfrost/OneConfig#123 or a crash signature."}
				}),
				&["key"]
			)
		),
		tool(
			"write_findings",
			"Add to the shared findings for a key, so the next ticket with the same \
			 problem starts from here. Write facts: cause, evidence, versions affected, \
			 what fixed it, what did not. No player names or personal details.",
			object(
				&json!({
					"key": {"type": "string", "description": "An issue key such as Polyfrost/OneConfig#123, or a short crash signature."},
					"content": {"type": "string", "description": "What to add, at most 4,000 characters."}
				}),
				&["key", "content"]
			)
		),
		tool(
			"reply",
			"Send this turn's one public reply to the player. Call update_ticket with \
			 your notes in the same response. Set macro_id when the reply uses a macro \
			 and article_id when it answers from an article. A reply with a link off \
			 the allowlist waits for staff approval.",
			object(
				&json!({
					"content": {"type": "string", "description": "The reply, at most 4,000 characters."},
					"macro_id": {"type": "string", "description": "The macro this reply uses, if any."},
					"article_id": {"type": "string", "description": "The Knowledgebase article this reply answers from, if any. The player sees it as a card under the reply."},
					"broken_promise": {"type": "string", "description": BROKEN_PROMISE},
					"links": {
						"type": "array",
						"description": "One entry for each link in content that is off the allowlist, so staff can decide quickly. Leave it out when there is none.",
						"items": {
							"type": "object",
							"properties": {
								"url": {"type": "string", "description": "The link, exactly as written in content."},
								"reason": {"type": "string", "description": "Why the player needs it and who runs the site, in one line of at most 200 characters. No player names or personal details."},
								"suggest_site": {"type": "boolean", "description": "True to suggest that admins always allow this site. Only for the official site of a company or project that other players will need too, such as a graphics driver maker."}
							},
							"required": ["url", "reason"]
						}
					},
					"offers_fix": {"type": "boolean", "description": "True when the reply gives the player a fix or a step that should solve the problem. On Discord the player then gets It's fixed and I fixed it myself buttons. False or left out for questions, requests and everything else."}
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
			"Change the ticket's fields: your notes (agent_notes), subject, category, \
			 projects, tags, language, priority (raise only), status and resolution, or \
			 a snooze. Send only the fields you change.",
			object(
				&json!({
					"agent_notes": {"type": "string", "description": "Your notes, at most 40 lines, in English. Replaces the old notes."},
					"subject": {"type": "string", "maxLength": 60, "description": "A specific ticket title. Set it once the problem is clear, unless <subject> is already that specific: what goes wrong, and when or on which version. English, one line, no player names. Ignored when staff set the title."},
					"category": {"type": "string", "description": "crash, bug, performance, how_to, cosmetics_store, account, feature_request, partnership, appeal or other."},
					"project_ids": {"type": "array", "items": {"type": "string"}},
					"tags": {"type": "array", "items": {"type": "string"}},
					"language": {"type": "string", "description": "en, de, es, fr, pl, pt, tr or ru."},
					"priority": {"type": "integer"},
					"status": {"type": "string", "enum": statuses},
					"resolution": {"type": "string", "enum": resolutions},
					"resolution_detail": {"type": "string", "description": "Needed with third_party_mod: the mod's name."},
					"snoozed_until": {"type": "string", "description": "RFC 3339 time for an on_hold snooze."},
					"snooze_release": object(
						&json!({
							"project_id": {"type": "string", "description": "The project's id."},
							"mod_id": {"type": "string", "description": "For the OneClient bundles project: the bundled mod."},
							"version": {"type": "string", "description": "The version with the fix."}
						}),
						&["project_id", "version"]
					)
				}),
				&[]
			)
		),
		tool(
			"request_files",
			"Ask the player for files. The player gets a one-click Send in game and in \
			 the launcher. On Discord the file's location goes under this turn's reply \
			 in the same message, so don't repeat it there.",
			object(
				&json!({
					"kinds": {"type": "array", "items": {"type": "string", "enum": request_kinds}, "minItems": 1},
					"broken_promise": {"type": "string", "description": BROKEN_PROMISE}
				}),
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
			object(
				&json!({"watch_id": {"type": "string", "description": "The watch's id from <release_watches>."}}),
				&["watch_id"]
			)
		),
		tool(
			"join_incident",
			"Join this ticket to an active incident. The backend sends the incident's \
			 message, so don't repeat it.",
			object(
				&json!({"incident_id": {"type": "string"}}),
				&["incident_id"]
			)
		),
		tool(
			"track_issues",
			"Create or update the separate problems in this ticket, by key. Every \
			 problem the player raised gets its own key, and each moves on its own. The \
			 ticket can only be resolved once every key is done, and only put on hold \
			 once none is open. Fields you leave out keep their value; a new key starts \
			 open.",
			object(
				&json!({
					"issues": {
						"type": "array",
						"items": object(
							&json!({
								"key": {"type": "string", "description": "Short slug, such as polydium-crash-intel."},
								"title": {"type": "string", "description": "One line, no player details."},
								"state": {"type": "string", "enum": ["open", "waiting_player", "waiting_release", "done"], "description": "open: our turn. waiting_player: we asked for something. waiting_release: the fix is coming in a release. done: finished."},
								"resolution": {"type": "string", "description": "Required with done; the same values as the ticket's resolution."},
								"resolution_detail": {"type": "string", "description": "Only with done. Needed with third_party_mod: the mod's name."},
								"snooze_release": {"type": "object", "description": "With waiting_release: {project_id, mod_id?, version}. The ticket wakes when that release reaches the player."},
								"issue_ref": {"type": "object", "description": "A GitHub issue already linked to this ticket: {repo, number}."}
							}),
							&["key"]
						)
					}
				}),
				&["issues"]
			)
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
			 names, IDs, server addresses, chat lines or links to profiles, logs or \
			 attachments, and quote logs only from the redacted text. Write in English and describe the problem without proposing \
			 a fix. Once it's filed, that problem is done as bug_filed; a draft isn't \
			 filed yet.",
			object(
				&json!({
					"repo": {"type": "string", "description": "owner/name."},
					"fields": object(
						&json!({
							"title": {"type": "string", "description": "A short title naming the symptom and where it happens."},
							"summary": {"type": "string", "description": "One or two sentences."},
							"steps": {"type": "array", "items": {"type": "string"}, "description": "The steps in order, one per item, or a single \"Unknown\". Only steps the player gave or the log shows."},
							"expected": {"type": "string"},
							"actual": {"type": "string"},
							"versions": {"type": "string", "description": "Project, Minecraft, loader, OS, Java, renderer, GPU and launcher versions. Write \"Unknown\" for the ones nobody gave."},
							"logs": {"type": "string", "description": "Up to 100 lines quoted from the redacted log."},
							"log_attachment_id": {"type": "string", "description": "The log file these lines come from, from <attachments>."},
							"problem_areas": {"type": "string", "description": "Optional rough pointers: a class, feature or mixin."}
						}),
						&["title", "summary", "steps", "expected", "actual", "versions"]
					),
					"key": {"type": "string", "description": "The tracked issue key this bug belongs to, if you track issues."}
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
					"number": {"type": "integer"},
					"key": {"type": "string", "description": "The tracked issue key this bug belongs to, if you track issues."}
				}),
				&[]
			)
		),
		tool(
			"open_ticket",
			"Open another ticket for this player, only when they asked for one for a \
			 different problem. It starts with a copy of their message, both tickets \
			 show the other's number, and the player's ticket limits apply. Files stay \
			 on this ticket.",
			object(
				&json!({"message_id": {"type": "integer", "description": "The id of the player's message that describes the other problem, from <messages>."}}),
				&["message_id"]
			)
		),
		tool(
			"hand_off",
			"Hand the ticket to a person. The summary is the handoff note in English \
			 with Problem, Tried so far, Evidence, Likely cause and Player was told.",
			object(
				&json!({
					"reason": {"type": "string", "description": "A short snake_case reason, such as asked_for_person, not_sure or going_nowhere. Always self_harm when the player may be in danger or hurt themselves, and safety_threat when they threaten someone."},
					"summary": {"type": "string"}
				}),
				&["reason", "summary"]
			)
		),
		tool(
			"report_incident_candidate",
			"Tell staff this ticket looks like part of a new incident. You can't create \
			 incidents yourself.",
			object(
				&json!({
					"summary": {"type": "string"},
					"keywords": {
						"type": "array",
						"items": {"type": "string"},
						"minItems": 1,
						"maxItems": 5,
						"description": "1 to 5 whole words or short exact phrases from the problem, as players would write them in their first message, such as the error text or the feature that broke. Once staff open the incident, a new ticket in the same category that contains any one of them joins it, so leave out words that fit other problems, such as crash or launcher."
					}
				}),
				&["summary", "keywords"]
			)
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

/// A short line for staff about a tool call. Links are left out, since they can
/// be signed.
pub fn label(name: &str, input: &Value) -> String {
	let field = |key: &str| {
		let words: Vec<&str> = input
			.get(key)
			.and_then(Value::as_str)
			.unwrap_or_default()
			.split_whitespace()
			.map(|word| if word.contains("://") { "(link)" } else { word })
			.collect();
		words.join(" ")
	};
	let label = match name {
		"search_code" => format!("Searching {}: {}", field("repo"), field("q")),
		"find_files" => format!("Finding files in {}: {}", field("repo"), field("name")),
		"read_code" => format!("Reading {} {}", field("repo"), field("path")),
		"read_spark" => "Reading a spark profile".to_owned(),
		"search_sentry" => format!("Searching Sentry: {}", field("query")),
		"read_sentry_issue" => format!("Reading Sentry issue {}", field("issue_id")),
		"search_mods" => format!("Searching Modrinth: {}", field("q")),
		"inspect_mod" => format!("Inspecting the mod jar: {}", field("mod")),
		"read_mod_file" => {
			format!(
				"Reading {} from the mod jar: {}",
				field("path"),
				field("mod")
			)
		}
		"decompile_class" => {
			format!(
				"Decompiling {} from the mod jar: {}",
				field("class"),
				field("mod")
			)
		}
		"read_log" if !field("grep").is_empty() => {
			format!("Searching a log: {}", field("grep"))
		}
		"read_log" => "Reading a log".to_owned(),
		"search_articles" => format!("Searching the Knowledgebase: {}", field("q")),
		"read_article" => "Reading a Knowledgebase article".to_owned(),
		"list_macros" => format!("Looking through the macros: {}", field("q")),
		"read_macro" => "Reading a macro".to_owned(),
		"release_notes" => "Reading release notes".to_owned(),
		"search_issues" => format!("Searching issues: {}", field("q")),
		"search_findings" => format!("Searching findings: {}", field("q")),
		"read_findings" => format!("Reading findings: {}", field("key")),
		"write_findings" => format!("Saving findings: {}", field("key")),
		"reply" => "Sending the reply".to_owned(),
		"add_note" => "Adding a note".to_owned(),
		"update_ticket" => "Updating the ticket".to_owned(),
		"request_files" => "Requesting files".to_owned(),
		"file_issue" => format!("Filing an issue in {}", field("repo")),
		"open_ticket" => "Opening a new ticket".to_owned(),
		"hand_off" => "Handing the ticket to a person".to_owned(),
		USE_OPUS => "Moving to Opus".to_owned(),
		other => format!("Using {}", other.replace('_', " ")),
	};
	label.trim_end_matches([':', ' ']).to_owned()
}

fn ticket_write(
	tool: &'static str,
	ticket_id: Uuid,
	turn_id: Uuid,
	body: Map<String, Value>,
	kind: Kind,
) -> Route {
	Route {
		tool,
		arguments: json!({ "id": ticket_id, "body": with_turn(body, turn_id) }),
		kind,
	}
}

fn read(tool: &'static str, arguments: Map<String, Value>) -> Route {
	Route {
		tool,
		arguments: Value::Object(arguments),
		kind: Kind::Read,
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
		"search_articles" => {
			read("support_agent_articles", pick(input, &["q", "category"]))
		}
		"read_article" => {
			let mut arguments = Map::new();
			arguments.insert("id".to_owned(), input.get("article_id")?.clone());
			read("get_support_agent_article", arguments)
		}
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
		"search_issues" => {
			read("support_agent_search_issues", pick(input, &["repo", "q"]))
		}
		"track_issues" => Route {
			tool: "support_agent_issues",
			arguments: json!({
				"body": {
					"ticket_id": ticket_id,
					"turn_id": turn_id,
					"issues": input.get("issues")?
				}
			}),
			kind: Kind::Write,
		},
		"search_findings" => read("support_agent_findings", pick(input, &["q"])),
		"read_findings" => read("support_agent_findings", pick(input, &["key"])),
		"write_findings" => Route {
			tool: "support_agent_write_findings",
			arguments: json!({
				"body": {
					"key": input.get("key")?,
					"content": input.get("content")?,
					"ticket_id": ticket_id,
					"turn_id": turn_id
				}
			}),
			kind: Kind::Write,
		},
		"reply" => ticket_write(
			"support_agent_reply",
			ticket_id,
			turn_id,
			pick(
				input,
				&["content", "macro_id", "article_id", "links", "offers_fix"],
			),
			Kind::Reply,
		),
		"add_note" => ticket_write(
			"support_agent_note",
			ticket_id,
			turn_id,
			pick(input, &["content"]),
			Kind::Write,
		),
		"update_ticket" => ticket_write(
			"update_support_agent_ticket",
			ticket_id,
			turn_id,
			pick(
				input,
				&[
					"agent_notes",
					"subject",
					"category",
					"project_ids",
					"tags",
					"language",
					"priority",
					"status",
					"resolution",
					"resolution_detail",
					"snoozed_until",
					"snooze_release",
				],
			),
			Kind::Write,
		),
		"request_files" => ticket_write(
			"support_agent_requests",
			ticket_id,
			turn_id,
			pick(input, &["kinds"]),
			Kind::Write,
		),
		"add_release_watch" => ticket_write(
			"support_agent_add_release_watch",
			ticket_id,
			turn_id,
			pick(input, &["project_id", "mod_id", "version", "message"]),
			Kind::Write,
		),
		"remove_release_watch" => Route {
			tool: "support_agent_remove_release_watch",
			arguments: json!({
				"id": ticket_id,
				"watch_id": input.get("watch_id")?,
				"turn_id": turn_id
			}),
			kind: Kind::Write,
		},
		"join_incident" => ticket_write(
			"support_agent_join_incident",
			ticket_id,
			turn_id,
			pick(input, &["incident_id"]),
			Kind::Write,
		),
		"escalate" => ticket_write(
			"support_agent_escalate",
			ticket_id,
			turn_id,
			pick(input, &["question"]),
			Kind::Write,
		),
		"file_issue" => ticket_write(
			"support_agent_file_issue",
			ticket_id,
			turn_id,
			pick(input, &["repo", "fields", "key"]),
			Kind::Write,
		),
		"link_issue" => ticket_write(
			"support_agent_link_issue",
			ticket_id,
			turn_id,
			pick(input, &["issue_id", "repo", "number", "key"]),
			Kind::Write,
		),
		"open_ticket" => ticket_write(
			"support_agent_open_ticket",
			ticket_id,
			turn_id,
			pick(input, &["message_id"]),
			Kind::Write,
		),
		"hand_off" => ticket_write(
			"support_agent_handoff",
			ticket_id,
			turn_id,
			pick(input, &["reason", "summary"]),
			Kind::Handoff,
		),
		"report_incident_candidate" => Route {
			tool: "support_agent_incident_candidate",
			arguments: json!({
				"body": {
					"ticket_ids": [ticket_id],
					"summary": input.get("summary")?,
					"keywords": input.get("keywords").filter(|words| words.as_array().is_some_and(|words| (1..=5).contains(&words.len())))?
				}
			}),
			kind: Kind::Write,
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
			kind: Kind::Write,
		},
		_ => return None,
	})
}

#[cfg(test)]
mod tests {
	use serde_json::{Value, json};
	use uuid::Uuid;

	use super::{label, route};

	#[test]
	fn a_reply_carries_the_reasons_for_its_links() {
		let links = json!([{
			"url": "https://www.intel.com/x",
			"reason": "Intel's own driver page",
			"suggest_site": true
		}]);
		let input =
			json!({ "content": "[here](https://www.intel.com/x)", "links": links });
		let route = route("reply", &input, Uuid::nil(), Uuid::nil());
		assert_eq!(
			route.map(|route| route.arguments["body"]["links"].clone()),
			Some(links)
		);
	}

	#[test]
	fn an_incident_candidate_needs_keywords() {
		let keywords = |keywords: Value| {
			let input = json!({ "summary": "Cosmetics are gone", "keywords": keywords });
			route(
				"report_incident_candidate",
				&input,
				Uuid::nil(),
				Uuid::nil(),
			)
			.map(|route| route.arguments["body"]["keywords"].clone())
		};
		assert_eq!(keywords(json!(["cosmetics"])), Some(json!(["cosmetics"])));
		assert_eq!(keywords(json!([])), None);
		assert_eq!(keywords(json!(["a", "b", "c", "d", "e", "f"])), None);
	}

	#[test]
	fn a_new_ticket_opens_from_a_message_on_this_ticket() {
		let (ticket, turn) = (Uuid::now_v7(), Uuid::now_v7());
		let route = route("open_ticket", &json!({ "message_id": 7 }), ticket, turn)
			.expect("open_ticket has a route");
		assert_eq!(route.tool, "support_agent_open_ticket");
		assert_eq!(
			route.arguments,
			json!({ "id": ticket, "body": { "message_id": 7, "turn_id": turn } })
		);
	}

	#[test]
	fn labels_are_plain_and_leave_links_out() {
		assert_eq!(
			label("read_code", &json!({ "repo": "a/b", "path": "src/x.java" })),
			"Reading a/b src/x.java"
		);
		assert_eq!(
			label(
				"inspect_mod",
				&json!({ "mod": "https://x.example/m.jar?sig=secret" })
			),
			"Inspecting the mod jar: (link)"
		);
		assert_eq!(
			label("list_macros", &json!({})),
			"Looking through the macros"
		);
	}
}
