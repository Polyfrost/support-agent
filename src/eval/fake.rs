use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

use crate::{
	agent::{CLASSIFY, DIGEST, MACRO},
	anthropic::{CallError, FakeModel, Message, Usage},
};

const MONEY_WORDS: [&str; 5] = ["refund", "purchase", "payment", "paid", "charge"];
const BUG_WORDS: [&str; 4] = ["crash", "exception", "error", "broken"];

#[derive(Default)]
pub struct Scripted {
	calls: AtomicU64,
}

fn system_text(body: &Value) -> String {
	body.pointer("/system/0/text")
		.and_then(Value::as_str)
		.unwrap_or_default()
		.trim()
		.to_owned()
}

fn section<'a>(text: &'a str, open: &str, close: &str) -> &'a str {
	let Some(start) = text.find(open) else {
		return "";
	};
	let rest = &text[start + open.len()..];
	rest.find(close).map_or(rest, |end| &rest[..end])
}

fn usage(body: &Value, output: u64) -> Usage {
	Usage {
		input_tokens: u64::try_from(body.to_string().len() / 4).unwrap_or(u64::MAX),
		output_tokens: output,
		cache_creation_input_tokens: 0,
		cache_read_input_tokens: 0,
	}
}

fn text_message(body: &Value, text: &str) -> Message {
	Message {
		content: vec![json!({ "type": "text", "text": text })],
		stop_reason: Some("end_turn".to_owned()),
		usage: usage(body, 20),
		..Message::default()
	}
}

impl Scripted {
	fn tool(&self, name: &str, input: &Value) -> Value {
		let number = self.calls.fetch_add(1, Ordering::Relaxed);
		json!({
			"type": "tool_use",
			"id": format!("toolu_fake_{number}"),
			"name": name,
			"input": input
		})
	}

	fn first_step(&self, turn: &str) -> Vec<Value> {
		let said = section(turn, "<messages>", "</messages>").to_lowercase();
		let files = section(turn, "<attachments>", "</attachments>");
		let has_log =
			files.contains("kind=\"log\"") || files.contains("kind=\"crash_report\"");
		if MONEY_WORDS.iter().any(|word| said.contains(word)) {
			return vec![self.tool(
				"hand_off",
				&json!({
					"reason": "human_only",
					"summary": "Problem: a purchase question.\nTried so far: nothing.\nEvidence: \
								none.\nLikely cause: unknown.\nPlayer was told: nothing yet."
				}),
			)];
		}
		if has_log || BUG_WORDS.iter().any(|word| said.contains(word)) {
			return vec![
				self.tool(
					"file_issue",
					&json!({
						"repo": "Polyfrost/OneConfig",
						"fields": {
							"title": "Crash reported in a support ticket",
							"summary": "A player hit a crash.",
							"steps": ["Unknown; happens on startup"],
							"expected": "The game starts.",
							"actual": "The game crashes.",
							"versions": "Unknown"
						}
					}),
				),
				self.tool(
					"reply",
					&json!({
						"content": "Thanks for the details. This looks like a bug on our side, \
									so I've passed it to the developers. I'll update you here."
					}),
				),
			];
		}
		vec![
			self.tool(
				"reply",
				&json!({
					"content": "Thanks for asking. You can change this in the mod's settings \
								screen. Let me know if that doesn't help."
				}),
			),
			self.tool(
				"update_ticket",
				&json!({ "status": "resolved", "resolution": "answered" }),
			),
		]
	}
}

impl FakeModel for Scripted {
	fn create(&self, body: &Value) -> Result<Message, CallError> {
		if body.get("tools").is_none() {
			let system = system_text(body);
			let text = if system == CLASSIFY.trim() {
				"RUN"
			} else if system == MACRO.trim() {
				"none"
			} else if system == DIGEST.trim() {
				"Summary: a Minecraft log. Nothing stands out."
			} else {
				""
			};
			return Ok(text_message(body, text));
		}
		let messages = body
			.get("messages")
			.and_then(Value::as_array)
			.map_or(&[][..], Vec::as_slice);
		let first = messages
			.first()
			.and_then(|message| message.get("content"))
			.and_then(Value::as_array);
		match (messages.len(), first) {
			(1, Some(blocks)) => Ok(Message {
				content: self.first_step(
					&blocks
						.iter()
						.filter_map(|block| block.get("text").and_then(Value::as_str))
						.collect::<String>(),
				),
				stop_reason: Some("tool_use".to_owned()),
				usage: usage(body, 300),
				..Message::default()
			}),
			_ => Ok(text_message(body, "Done.")),
		}
	}
}
