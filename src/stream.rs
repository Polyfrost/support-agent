use futures::StreamExt;
use reqwest::Response;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::{
	anthropic::{ErrorDetail, Message},
	events::Parser,
};

/// What the model has written so far, sent while the response still runs.
/// Thinking and text come one finished paragraph at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step<'a> {
	Thinking(&'a str),
	Text(&'a str),
	Tool(&'a str),
}

pub type OnStep<'a> = &'a mut (dyn FnMut(Step<'_>) + Send);

pub enum Broken {
	Api(ErrorDetail),
	Transport(String),
	/// A whole response that doesn't parse. Asking again would pay for it twice.
	Unreadable(String),
}

fn kind(block: &Value) -> &str {
	block
		.get("type")
		.and_then(Value::as_str)
		.unwrap_or_default()
}

fn step(block: &Value, from: usize, to: usize, on_step: OnStep<'_>) {
	let field = kind(block);
	let Some(text) = block
		.get(field)
		.and_then(Value::as_str)
		.and_then(|text| text.get(from..to))
		.filter(|text| !text.trim().is_empty())
	else {
		return;
	};
	match field {
		"thinking" => on_step(Step::Thinking(text)),
		"text" => on_step(Step::Text(text)),
		_ => {}
	}
}

/// Sends the steps of a response that came back whole.
pub fn replay(message: &Message, on_step: OnStep<'_>) {
	for block in &message.content {
		if kind(block) == "tool_use" {
			on_step(Step::Tool(
				block
					.get("name")
					.and_then(Value::as_str)
					.unwrap_or_default(),
			));
		}
		step(block, 0, len(block), on_step);
	}
}

fn len(block: &Value) -> usize {
	block
		.get(kind(block))
		.and_then(Value::as_str)
		.map_or(0, str::len)
}

/// Builds the message a request without streaming would have returned.
#[derive(Default)]
struct Assembler {
	message: Map<String, Value>,
	content: Vec<Value>,
	open: Option<Value>,
	input: String,
	sent: usize,
	done: bool,
}

impl Assembler {
	fn push(&mut self, event: &mut Value, on_step: OnStep<'_>) -> Result<(), Broken> {
		match kind(event) {
			"message_start" => {
				if let Some(Value::Object(message)) =
					event.get_mut("message").map(Value::take)
				{
					self.message = message;
				}
			}
			"content_block_start" => {
				let block = event
					.get_mut("content_block")
					.map(Value::take)
					.unwrap_or_default();
				if kind(&block) == "tool_use" {
					let name = block.get("name").and_then(Value::as_str);
					on_step(Step::Tool(name.unwrap_or_default()));
				}
				self.input.clear();
				self.sent = 0;
				self.open = Some(block);
			}
			"content_block_delta" => {
				if let Some(delta) = event.get("delta") {
					self.delta(delta, on_step);
				}
			}
			"content_block_stop" => self.close(on_step),
			"message_delta" => {
				if let Some(Value::Object(delta)) =
					event.get_mut("delta").map(Value::take)
				{
					self.message.extend(delta);
				}
				if let Some(Value::Object(usage)) =
					event.get_mut("usage").map(Value::take)
				{
					let total = self.message.entry("usage").or_insert_with(|| json!({}));
					if let Some(total) = total.as_object_mut() {
						total.extend(
							usage.into_iter().filter(|(_, value)| !value.is_null()),
						);
					}
				}
			}
			"message_stop" => self.done = true,
			"error" => {
				let error = event
					.get_mut("error")
					.map(Value::take)
					.and_then(|error| ErrorDetail::deserialize(error).ok())
					.unwrap_or_default();
				return Err(Broken::Api(error));
			}
			_ => {}
		}
		Ok(())
	}

	fn delta(&mut self, delta: &Value, on_step: OnStep<'_>) {
		let Some(block) = &mut self.open else {
			return;
		};
		let (from, field) = match kind(delta) {
			"text_delta" => ("text", "text"),
			"thinking_delta" => ("thinking", "thinking"),
			"signature_delta" => ("signature", "signature"),
			"input_json_delta" => {
				self.input.push_str(
					delta
						.get("partial_json")
						.and_then(Value::as_str)
						.unwrap_or_default(),
				);
				return;
			}
			_ => return,
		};
		let more = delta.get(from).and_then(Value::as_str).unwrap_or_default();
		match block.get_mut(field) {
			Some(Value::String(text)) => text.push_str(more),
			_ => block[field] = json!(more),
		}
		if field == "signature" {
			return;
		}
		let end = block
			.get(field)
			.and_then(Value::as_str)
			.and_then(|text| text.get(self.sent..))
			.and_then(|text| text.rfind("\n\n"))
			.map(|at| self.sent + at + 2);
		if let Some(end) = end {
			step(block, self.sent, end, on_step);
			self.sent = end;
		}
	}

	fn close(&mut self, on_step: OnStep<'_>) {
		let Some(mut block) = self.open.take() else {
			return;
		};
		if !self.input.is_empty() {
			block["input"] =
				serde_json::from_str(&self.input).unwrap_or_else(|_| json!({}));
		}
		step(&block, self.sent, len(&block), on_step);
		if kind(&block) == "fallback" {
			// The model that takes over reads only the text before it. The API
			// rejects the first model's thinking, and its tool calls must not run.
			self.content
				.retain(|block| matches!(kind(block), "text" | "fallback"));
			if let Some(model) = block.pointer("/to/model") {
				self.message.insert("model".to_owned(), model.clone());
			}
		}
		self.content.push(block);
	}

	fn finish(mut self) -> Result<Message, Broken> {
		if !self.done {
			return Err(Broken::Transport(
				"the stream ended before the message did".to_owned(),
			));
		}
		self.message
			.insert("content".to_owned(), Value::Array(self.content));
		Message::deserialize(Value::Object(self.message))
			.map_err(|error| Broken::Unreadable(error.to_string()))
	}
}

pub async fn read(response: Response, on_step: OnStep<'_>) -> Result<Message, Broken> {
	let mut body = response.bytes_stream();
	let mut parser = Parser::default();
	let mut assembler = Assembler::default();
	while !assembler.done {
		let Some(chunk) = body.next().await else {
			break;
		};
		let chunk =
			chunk.map_err(|error| Broken::Transport(error.without_url().to_string()))?;
		let mut result = Ok(());
		parser.push(&chunk, |_, data| {
			if result.is_ok()
				&& let Ok(mut event) = serde_json::from_str::<Value>(data)
			{
				result = assembler.push(&mut event, on_step);
			}
		});
		result?;
	}
	assembler.finish()
}

#[cfg(test)]
mod tests {
	use serde_json::{Value, json};

	use super::{Assembler, Broken, Step};
	use crate::anthropic::Message;

	fn assemble(events: Vec<Value>) -> (Result<Message, Broken>, Vec<String>) {
		let mut steps = Vec::new();
		let mut assembler = Assembler::default();
		for mut event in events {
			let pushed = assembler.push(&mut event, &mut |step| {
				steps.push(match step {
					Step::Thinking(text) => format!("thinking {}", text.trim()),
					Step::Text(text) => format!("text {}", text.trim()),
					Step::Tool(name) => format!("tool {name}"),
				});
			});
			if let Err(error) = pushed {
				return (Err(error), steps);
			}
		}
		(assembler.finish(), steps)
	}

	fn start(block: &Value) -> Value {
		json!({ "type": "content_block_start", "index": 0, "content_block": block })
	}

	fn delta(delta: &Value) -> Value {
		json!({ "type": "content_block_delta", "index": 0, "delta": delta })
	}

	fn opening() -> Value {
		json!({ "type": "message_start", "message": {
			"model": "claude-sonnet-5-6", "content": [], "stop_reason": null,
			"usage": { "input_tokens": 5, "cache_read_input_tokens": 70, "output_tokens": 1 }
		} })
	}

	#[test]
	fn only_a_whole_response_counts_as_unreadable() {
		let mut start = opening();
		start["message"]["model"] = json!(5);
		let (cut, _) = assemble(vec![start.clone()]);
		assert!(matches!(cut, Err(Broken::Transport(_))));
		let (whole, _) = assemble(vec![start, json!({ "type": "message_stop" })]);
		assert!(matches!(whole, Err(Broken::Unreadable(_))));
	}

	#[test]
	fn a_stream_builds_the_whole_message() {
		let stop = json!({ "type": "content_block_stop", "index": 0 });
		let (message, steps) = assemble(vec![
			opening(),
			start(&json!({ "type": "thinking", "thinking": "", "signature": "" })),
			delta(&json!({ "type": "thinking_delta", "thinking": "One.\n" })),
			delta(&json!({ "type": "thinking_delta", "thinking": "\nTw" })),
			delta(&json!({ "type": "thinking_delta", "thinking": "o." })),
			delta(&json!({ "type": "signature_delta", "signature": "s" })),
			stop.clone(),
			json!({ "type": "ping" }),
			start(
				&json!({ "type": "tool_use", "id": "a", "name": "reply", "input": {} }),
			),
			delta(
				&json!({ "type": "input_json_delta", "partial_json": "{\"content\":" }),
			),
			delta(&json!({ "type": "input_json_delta", "partial_json": "\"hi\"}" })),
			stop.clone(),
			start(
				&json!({ "type": "tool_use", "id": "b", "name": "use_opus", "input": {} }),
			),
			stop,
			json!({ "type": "message_delta", "delta": { "stop_reason": "tool_use" },
				"usage": { "output_tokens": 40, "input_tokens": null } }),
			json!({ "type": "message_stop" }),
		]);
		let message = message.ok().unwrap();
		assert_eq!(
			message.content,
			[
				json!({ "type": "thinking", "thinking": "One.\n\nTwo.", "signature": "s" }),
				json!({ "type": "tool_use", "id": "a", "name": "reply", "input": { "content": "hi" } }),
				json!({ "type": "tool_use", "id": "b", "name": "use_opus", "input": {} }),
			]
		);
		assert_eq!(message.stop_reason.as_deref(), Some("tool_use"));
		assert_eq!(
			(message.usage.prompt(), message.usage.output_tokens),
			(75, 40)
		);
		assert_eq!(
			steps,
			[
				"thinking One.",
				"thinking Two.",
				"tool reply",
				"tool use_opus"
			]
		);
	}

	#[test]
	fn a_model_that_takes_over_drops_the_first_ones_thinking_and_tools() {
		let stop = json!({ "type": "content_block_stop", "index": 0 });
		let fallback = json!({ "type": "fallback", "from": { "model": "claude-sonnet-5-6" },
			"to": { "model": "claude-opus-5-6" } });
		let (message, _) = assemble(vec![
			opening(),
			start(&json!({ "type": "thinking", "thinking": "x", "signature": "s" })),
			stop.clone(),
			start(&json!({ "type": "text", "text": "Hello" })),
			stop.clone(),
			start(
				&json!({ "type": "tool_use", "id": "a", "name": "reply", "input": {} }),
			),
			stop.clone(),
			start(&fallback),
			stop.clone(),
			start(&json!({ "type": "text", "text": " there" })),
			stop,
			json!({ "type": "message_stop" }),
		]);
		let message = message.ok().unwrap();
		assert_eq!(
			message.content,
			[
				json!({ "type": "text", "text": "Hello" }),
				fallback,
				json!({ "type": "text", "text": " there" }),
			]
		);
		assert_eq!(message.model.as_deref(), Some("claude-opus-5-6"));
	}

	#[test]
	fn a_cut_or_failed_stream_is_an_error() {
		assert!(matches!(
			assemble(vec![opening()]).0,
			Err(Broken::Transport(_))
		));
		let error = json!({ "type": "error", "error": { "type": "overloaded_error", "message": "Overloaded" } });
		let (failed, _) = assemble(vec![opening(), error]);
		assert!(
			matches!(failed, Err(Broken::Api(error)) if error.kind == "overloaded_error")
		);
	}
}
