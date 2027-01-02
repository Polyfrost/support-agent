use std::{collections::HashMap, sync::Arc, time::Duration};

use reqwest::{Client, StatusCode, header::HeaderMap};
use serde::Deserialize;
use serde_json::Value;
use thiserror::Error;
use tokio::time::{Instant, sleep};

use crate::{
	config::Secret,
	stream::{self, Broken, OnStep},
};

pub const API_VERSION: &str = "2026-10-21";
pub const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
const MAX_RETRIES: u32 = 2;
const MAX_RATE_WAITS: u32 = 5;
const CALL_TIMEOUT: Duration = Duration::from_secs(280);
const HAIKU_LONG_PROMPT: u64 = 100_000;
const SPEND_LIMIT: &str = "enforced_spend_limit_reached";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Model {
	Haiku,
	Sonnet,
	Opus,
}

struct Prices {
	input: f64,
	output: f64,
	write: f64,
	read: f64,
}

impl Model {
	pub fn id(self) -> &'static str {
		match self {
			Self::Haiku => "claude-haiku-5-5",
			Self::Sonnet => "claude-sonnet-5-6",
			Self::Opus => "claude-opus-5-6",
		}
	}

	pub fn tier(self) -> &'static str {
		match self {
			Self::Haiku => "haiku",
			Self::Sonnet => "sonnet",
			Self::Opus => "opus",
		}
	}

	pub fn from_tier(tier: &str) -> Option<Self> {
		match tier {
			"haiku" => Some(Self::Haiku),
			"sonnet" => Some(Self::Sonnet),
			"opus" => Some(Self::Opus),
			_ => None,
		}
	}

	pub fn from_name(name: &str) -> Option<Self> {
		let name = name.trim();
		Self::from_tier(name).or_else(|| {
			[Self::Haiku, Self::Sonnet, Self::Opus]
				.into_iter()
				.find(|model| model.id() == name)
		})
	}

	pub fn has_fallbacks(self) -> bool {
		matches!(self, Self::Sonnet | Self::Opus)
	}

	fn prices(self, prompt_tokens: u64) -> Prices {
		match self {
			Self::Haiku if prompt_tokens > HAIKU_LONG_PROMPT => Prices {
				input: 0.50,
				output: 2.50,
				write: 0.625,
				read: 0.05,
			},
			Self::Haiku => Prices {
				input: 0.10,
				output: 0.50,
				write: 0.125,
				read: 0.01,
			},
			Self::Sonnet => Prices {
				input: 2.00,
				output: 10.00,
				write: 2.50,
				read: 0.10,
			},
			Self::Opus => Prices {
				input: 4.00,
				output: 20.00,
				write: 5.00,
				read: 0.20,
			},
		}
	}
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
pub struct Usage {
	#[serde(default)]
	pub input_tokens: u64,
	#[serde(default)]
	pub output_tokens: u64,
	#[serde(default)]
	pub cache_creation_input_tokens: u64,
	#[serde(default)]
	pub cache_read_input_tokens: u64,
}

#[expect(
	clippy::cast_precision_loss,
	reason = "token counts stay far below 2^52"
)]
fn per_million(tokens: u64, price: f64) -> f64 {
	tokens as f64 * price / 1_000_000.0
}

impl Usage {
	pub fn prompt(&self) -> u64 {
		self.input_tokens
			+ self.cache_creation_input_tokens
			+ self.cache_read_input_tokens
	}

	pub fn cost(&self, model: Model) -> f64 {
		let prices = model.prices(self.prompt());
		per_million(self.input_tokens, prices.input)
			+ per_million(self.output_tokens, prices.output)
			+ per_million(self.cache_creation_input_tokens, prices.write)
			+ per_million(self.cache_read_input_tokens, prices.read)
	}
}

#[derive(Debug, Default, Deserialize)]
pub struct StopDetails {
	#[serde(default)]
	pub category: Option<String>,
	#[serde(default)]
	pub explanation: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct Message {
	#[serde(default)]
	pub model: Option<String>,
	#[serde(default)]
	pub content: Vec<Value>,
	#[serde(default)]
	pub stop_reason: Option<String>,
	#[serde(default)]
	pub stop_details: Option<StopDetails>,
	#[serde(default)]
	pub usage: Usage,
}

impl Message {
	pub fn refused(&self) -> bool {
		self.stop_reason.as_deref() == Some("refusal")
	}

	pub fn refusal_reason(&self) -> String {
		let details = self.stop_details.as_ref();
		let category = details
			.and_then(|details| details.category.as_deref())
			.map(str::trim)
			.filter(|category| !category.is_empty());
		let mut reason = match category {
			Some(category) => {
				format!("The model declined to answer (category: {category}).")
			}
			None => "The model declined to answer (no category given).".to_owned(),
		};
		if let Some(explanation) = details
			.and_then(|details| details.explanation.as_deref())
			.map(str::trim)
			.filter(|explanation| !explanation.is_empty())
		{
			reason.push(' ');
			reason.push_str(explanation);
		}
		reason
	}

	pub fn served_by(&self, requested: Model) -> Option<&str> {
		self.model
			.as_deref()
			.filter(|served| !served.is_empty() && *served != requested.id())
	}

	pub fn text(&self) -> String {
		self.content
			.iter()
			.filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
			.filter_map(|block| block.get("text").and_then(Value::as_str))
			.collect::<Vec<_>>()
			.join("")
	}
}

#[derive(Debug, Error)]
pub enum CallError {
	#[error("no key is configured for key_ref {0}")]
	UnknownKey(String),
	#[error("the key's organization is out of credit")]
	Balance,
	#[error("the API answered {status} {kind}: {message}")]
	Api {
		status: u16,
		kind: String,
		message: String,
	},
	#[error("the request failed: {0}")]
	Transport(String),
	#[error("the turn ran out of time")]
	Deadline,
}

#[derive(Debug, Default, Deserialize)]
struct ErrorBody {
	#[serde(default)]
	error: ErrorDetail,
}

#[derive(Debug, Default, Deserialize)]
pub struct ErrorDetail {
	#[serde(default, rename = "type")]
	pub kind: String,
	#[serde(default)]
	message: String,
	#[serde(default)]
	details: Option<ErrorCode>,
}

#[derive(Debug, Default, Deserialize)]
struct ErrorCode {
	#[serde(default)]
	error_code: Option<String>,
}

fn retry_after(headers: &HeaderMap) -> Option<Duration> {
	headers
		.get("retry-after")
		.and_then(|value| value.to_str().ok())
		.and_then(|value| value.trim().parse::<f64>().ok())
		.filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
		.map(Duration::from_secs_f64)
}

fn backoff(attempt: u32) -> Duration {
	Duration::from_secs(1 << attempt.min(5))
}

fn is_balance(status: StatusCode, error: &ErrorDetail) -> bool {
	let code = error
		.details
		.as_ref()
		.and_then(|details| details.error_code.as_deref());
	status == StatusCode::PAYMENT_REQUIRED
		|| error.kind == "billing_error"
		|| code == Some(SPEND_LIMIT)
		// Used-up prepaid credit is a plain 400, only its message says so.
		|| (status == StatusCode::BAD_REQUEST
			&& error.message.to_lowercase().contains("credit balance"))
}

/// The status an error in a stream would have had as a plain response.
fn status_of(kind: &str) -> StatusCode {
	match kind {
		"overloaded_error" => StatusCode::SERVICE_UNAVAILABLE,
		"rate_limit_error" => StatusCode::TOO_MANY_REQUESTS,
		"timeout_error" => StatusCode::GATEWAY_TIMEOUT,
		"api_error" => StatusCode::INTERNAL_SERVER_ERROR,
		"billing_error" => StatusCode::PAYMENT_REQUIRED,
		_ => StatusCode::BAD_REQUEST,
	}
}

fn retryable(status: StatusCode) -> bool {
	matches!(
		status.as_u16(),
		408 | 409 | 429 | 500 | 502 | 503 | 504 | 529
	)
}

pub trait FakeModel: Send + Sync {
	fn create(&self, body: &Value) -> Result<Message, CallError>;
}

pub struct Anthropic {
	http: Client,
	base: String,
	keys: HashMap<String, Secret>,
	fake: Option<Arc<dyn FakeModel>>,
}

impl Anthropic {
	pub fn new(http: Client, base: String, keys: HashMap<String, Secret>) -> Self {
		Self {
			http,
			base,
			keys,
			fake: None,
		}
	}

	pub fn faked(http: Client, key_ref: &str, fake: Arc<dyn FakeModel>) -> Self {
		Self {
			http,
			base: String::new(),
			keys: HashMap::from([(key_ref.to_owned(), Secret::new(String::new()))]),
			fake: Some(fake),
		}
	}

	pub fn has_key(&self, key_ref: &str) -> bool {
		self.keys.contains_key(key_ref)
	}

	pub async fn create(
		&self,
		key_ref: &str,
		body: &Value,
		deadline: Instant,
	) -> Result<Message, CallError> {
		self.send(key_ref, body, deadline, None).await
	}

	/// Like [`Self::create`], but streams the response and hands over what the
	/// model writes as it comes in. A retry starts the steps over.
	pub async fn stream(
		&self,
		key_ref: &str,
		body: &Value,
		deadline: Instant,
		on_step: OnStep<'_>,
	) -> Result<Message, CallError> {
		self.send(key_ref, body, deadline, Some(on_step)).await
	}

	async fn send(
		&self,
		key_ref: &str,
		body: &Value,
		deadline: Instant,
		mut on_step: Option<OnStep<'_>>,
	) -> Result<Message, CallError> {
		let key = self
			.keys
			.get(key_ref)
			.ok_or_else(|| CallError::UnknownKey(key_ref.to_owned()))?;
		if let Some(fake) = &self.fake {
			let message = fake.create(body)?;
			if let Some(on_step) = on_step {
				stream::replay(&message, on_step);
			}
			return Ok(message);
		}
		let url = format!("{}/v1/messages", self.base);
		let streamed = on_step.is_some().then(|| {
			let mut body = body.clone();
			body["stream"] = Value::Bool(true);
			body
		});
		let body = streamed.as_ref().unwrap_or(body);
		let mut failures = 0;
		let mut rate_waits = 0;
		loop {
			let now = Instant::now();
			if now >= deadline {
				return Err(CallError::Deadline);
			}
			let mut request = self
				.http
				.post(&url)
				.header("x-api-key", key.expose())
				.header("anthropic-version", API_VERSION);
			if body.get("fallbacks").is_some() {
				request = request.header("anthropic-beta", FALLBACK_BETA);
			}
			let sent = request
				.timeout((deadline - now).min(CALL_TIMEOUT))
				.json(body)
				.send()
				.await;
			let failed = match sent {
				Ok(response) if response.status().is_success() => {
					let Some(on_step) = on_step.as_deref_mut() else {
						return response.json::<Message>().await.map_err(|error| {
							CallError::Transport(error.without_url().to_string())
						});
					};
					match stream::read(response, on_step).await {
						Ok(message) => return Ok(message),
						Err(Broken::Api(error)) => {
							Ok((status_of(&error.kind), None, error))
						}
						Err(Broken::Transport(error)) => Err(error),
						Err(Broken::Unreadable(error)) => {
							return Err(CallError::Transport(error));
						}
					}
				}
				Ok(response) => {
					let status = response.status();
					let waited = retry_after(response.headers());
					let error =
						response.json::<ErrorBody>().await.unwrap_or_default().error;
					Ok((status, waited, error))
				}
				Err(error) => Err(error.without_url().to_string()),
			};
			let wait = match failed {
				Ok((status, waited, error)) => {
					if is_balance(status, &error) {
						return Err(CallError::Balance);
					}
					let rate_limited =
						status == StatusCode::TOO_MANY_REQUESTS && waited.is_some();
					let allowed = if rate_limited {
						rate_waits < MAX_RATE_WAITS
					} else {
						failures < MAX_RETRIES
					};
					if !retryable(status) || !allowed {
						return Err(CallError::Api {
							status: status.as_u16(),
							kind: error.kind,
							message: error.message,
						});
					}
					if rate_limited {
						rate_waits += 1;
					} else {
						failures += 1;
					}
					tracing::warn!(status = status.as_u16(), kind = %error.kind, "the API asked for a retry");
					waited.unwrap_or_else(|| backoff(failures))
				}
				Err(error) => {
					if failures >= MAX_RETRIES {
						return Err(CallError::Transport(error));
					}
					failures += 1;
					tracing::warn!(%error, "the API request failed, retrying");
					backoff(failures)
				}
			};
			if Instant::now() + wait >= deadline {
				return Err(CallError::Deadline);
			}
			sleep(wait).await;
		}
	}
}

#[cfg(test)]
mod tests {
	use std::{
		collections::HashMap,
		io::{Read, Write},
		net::TcpListener,
		sync::mpsc,
		time::Duration,
	};

	use reqwest::{Client, StatusCode};
	use serde_json::json;
	use tokio::time::Instant;

	use super::{Anthropic, CallError, ErrorDetail, Secret, is_balance};
	use crate::stream::Step;

	#[tokio::test]
	async fn a_step_arrives_before_the_response_ends() {
		let listener = TcpListener::bind("127.0.0.1:0").unwrap();
		let base = format!("http://{}", listener.local_addr().unwrap());
		let (seen, wait) = mpsc::channel::<String>();
		let server = std::thread::spawn(move || {
			let (mut socket, _) = listener.accept().unwrap();
			let mut request = Vec::new();
			let mut chunk = [0; 1024];
			while !String::from_utf8_lossy(&request).contains("\"stream\":true") {
				let read = socket.read(&mut chunk).unwrap();
				assert!(read > 0);
				request.extend_from_slice(&chunk[..read]);
			}
			let events = |events: &[serde_json::Value]| {
				events
					.iter()
					.map(|event| format!("data: {event}\n\n"))
					.collect::<String>()
			};
			let head = "HTTP/1.1 200 OK\r\ncontent-type: \
			            text/event-stream\r\nconnection: close\r\n\r\n";
			let first = events(&[
				json!({ "type": "message_start", "message": {} }),
				json!({ "type": "content_block_start", "content_block": { "type": "thinking", "thinking": "" } }),
				json!({ "type": "content_block_delta", "delta": { "type": "thinking_delta", "thinking": "Look" } }),
				json!({ "type": "content_block_stop" }),
			]);
			socket
				.write_all(format!("{head}{first}").as_bytes())
				.unwrap();
			let step = wait.recv_timeout(Duration::from_secs(10)).unwrap();
			let last = events(&[json!({ "type": "message_stop" })]);
			socket.write_all(last.as_bytes()).unwrap();
			step
		});
		let _ = rustls::crypto::ring::default_provider().install_default();
		let keys = HashMap::from([("test".to_owned(), Secret::new(String::new()))]);
		let message = Anthropic::new(Client::new(), base, keys)
			.stream(
				"test",
				&json!({}),
				Instant::now() + Duration::from_secs(20),
				&mut |step| {
					if let Step::Thinking(text) = step {
						seen.send(text.to_owned()).unwrap();
					}
				},
			)
			.await
			.unwrap();
		assert_eq!(message.content.len(), 1);
		assert_eq!(server.join().unwrap(), "Look");
	}

	#[tokio::test]
	async fn only_a_cut_off_stream_is_asked_again() {
		let _ = rustls::crypto::ring::default_provider().install_default();
		let start = json!({ "type": "message_start", "message": { "model": 5 } });
		let stop = json!({ "type": "message_stop" });
		let cut = format!("data: {start}\n\n");
		let whole = format!("{cut}data: {stop}\n\n");
		for (first, asked) in [(&whole, 1), (&cut, 2)] {
			let listener = TcpListener::bind("127.0.0.1:0").unwrap();
			let base = format!("http://{}", listener.local_addr().unwrap());
			let answers = [first.clone(), whole.clone()];
			let (seen, requests) = mpsc::channel();
			std::thread::spawn(move || {
				for answer in answers {
					let (mut socket, _) = listener.accept().unwrap();
					let mut request = Vec::new();
					let mut chunk = [0; 1024];
					while !String::from_utf8_lossy(&request).contains("\"stream\":true") {
						let read = socket.read(&mut chunk).unwrap();
						assert!(read > 0);
						request.extend_from_slice(&chunk[..read]);
					}
					seen.send(()).unwrap();
					let head = "HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n";
					socket
						.write_all(format!("{head}{answer}").as_bytes())
						.unwrap();
				}
			});
			let keys = HashMap::from([("test".to_owned(), Secret::new(String::new()))]);
			let result = Anthropic::new(Client::new(), base, keys)
				.stream(
					"test",
					&json!({}),
					Instant::now() + Duration::from_secs(20),
					&mut |_| {},
				)
				.await;
			assert!(matches!(result, Err(CallError::Transport(_))));
			assert_eq!(requests.try_iter().count(), asked);
		}
	}

	#[test]
	fn used_up_credit_switches_keys() {
		let error = |message: &str| ErrorDetail {
			kind: "invalid_request_error".to_owned(),
			message: message.to_owned(),
			details: None,
		};
		assert!(is_balance(
			StatusCode::BAD_REQUEST,
			&error("Your credit balance is too low to access the Anthropic API.")
		));
		assert!(!is_balance(
			StatusCode::BAD_REQUEST,
			&error("messages: at least one message is required")
		));
	}
}
