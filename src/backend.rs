use std::{
	collections::{HashMap, HashSet},
	sync::{Arc, Mutex as StdMutex},
	time::Duration
};

use reqwest::{
	Client,
	header::{HeaderName, HeaderValue}
};
use rmcp::{
	Peer,
	RoleClient,
	ServiceError,
	ServiceExt,
	model::{CallToolRequestParams, CallToolResult},
	service::RunningService,
	transport::{
		StreamableHttpClientTransport,
		streamable_http_client::StreamableHttpClientTransportConfig
	}
};
use serde::Deserialize;
use serde_json::Value;
use thiserror::Error;
use tokio::{sync::Mutex, time::sleep};
use uuid::Uuid;

use crate::config::Secret;

pub const TOKEN_HEADER: &str = "x-api-token";
pub const RUN_HEADER: &str = "x-agent-run";
const NO_TOOL: &str = "There is no tool named";
const RECONNECT_WAITS: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(15)];
const MAX_RESPONSE: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ToolError {
	pub status: u16,
	pub code: String,
	pub retry_after: Option<Duration>,
	pub text: String
}

impl ToolError {
	pub fn is(&self, status: u16, code: &str) -> bool {
		self.status == status && self.code == code
	}
}

#[derive(Debug, Error)]
pub enum CallFailure {
	#[error("the backend has no tool named {0}")]
	Missing(String),
	#[error("the tool answered {}: {}", .0.status, .0.code)]
	Tool(ToolError),
	#[error("couldn't reach the backend: {0}")]
	Connection(String)
}

#[derive(Debug, Deserialize)]
struct Failure {
	#[serde(default)]
	status: u16,
	#[serde(default)]
	error: String
}

#[derive(Debug, Default, Deserialize)]
struct ErrorBody {
	#[serde(default)]
	error: String,
	#[serde(default)]
	retry_after: Option<u64>
}

struct Session {
	service: RunningService<RoleClient, ()>,
	tools: HashSet<String>
}

pub trait Stub: Send + Sync {
	fn tools(&self) -> &HashSet<String>;

	fn call(&self, name: &str, arguments: Value) -> Result<Value, CallFailure>;
}

pub struct Backend {
	url: String,
	http: Client,
	headers: HashMap<HeaderName, HeaderValue>,
	session: Mutex<Option<Session>>,
	missing: StdMutex<HashSet<String>>,
	stub: Option<Arc<dyn Stub>>
}

fn header_value(value: &str) -> Result<HeaderValue, String> {
	let mut value = HeaderValue::from_str(value)
		.map_err(|_| "a header value isn't valid".to_owned())?;
	value.set_sensitive(true);
	Ok(value)
}

fn text_of(result: &CallToolResult) -> String {
	result
		.content
		.iter()
		.filter_map(|block| serde_json::to_value(block).ok())
		.filter_map(|block| block.get("text").and_then(Value::as_str).map(str::to_owned))
		.collect::<String>()
}

fn tool_error(text: String) -> ToolError {
	let failure = serde_json::from_str::<Failure>(&text).ok();
	let status = failure.as_ref().map_or(0, |failure| failure.status);
	let body = failure
		.as_ref()
		.and_then(|failure| serde_json::from_str::<ErrorBody>(&failure.error).ok())
		.unwrap_or_default();
	ToolError {
		status,
		code: body.error,
		retry_after: body.retry_after.map(Duration::from_secs),
		text
	}
}

impl Backend {
	pub fn new(
		http: Client,
		base: &str,
		token: &Secret,
		run_id: Uuid
	) -> Result<Self, String> {
		let mut headers = HashMap::new();
		headers.insert(
			HeaderName::from_static(TOKEN_HEADER),
			header_value(token.expose())?
		);
		headers.insert(
			HeaderName::from_static(RUN_HEADER),
			header_value(&run_id.to_string())?
		);
		Ok(Self {
			url: format!("{base}/mcp"),
			http,
			headers,
			session: Mutex::new(None),
			missing: StdMutex::new(HashSet::new()),
			stub: None
		})
	}

	pub fn stubbed(http: Client, stub: Arc<dyn Stub>) -> Self {
		Self {
			url: String::new(),
			http,
			headers: HashMap::new(),
			session: Mutex::new(None),
			missing: StdMutex::new(HashSet::new()),
			stub: Some(stub)
		}
	}

	async fn connect(&self) -> Result<Session, String> {
		let config = StreamableHttpClientTransportConfig::with_uri(self.url.clone())
			.custom_headers(self.headers.clone())
			.max_json_response_size(MAX_RESPONSE);
		let transport =
			StreamableHttpClientTransport::with_client(self.http.clone(), config);
		let service = ().serve(transport).await.map_err(|error| error.to_string())?;
		let tools = service
			.peer()
			.list_all_tools()
			.await
			.map_err(|error| error.to_string())?
			.into_iter()
			.map(|tool| tool.name.to_string())
			.collect::<HashSet<_>>();
		tracing::info!(tools = tools.len(), "connected to the support MCP server");
		Ok(Session { service, tools })
	}

	async fn peer(&self) -> Result<(Peer<RoleClient>, HashSet<String>), String> {
		let mut session = self.session.lock().await;
		if session.is_none() {
			*session = Some(self.connect().await?);
		}
		let session = session.as_ref().ok_or("no session")?;
		Ok((session.service.peer().clone(), session.tools.clone()))
	}

	async fn reset(&self) {
		if let Some(session) = self.session.lock().await.take() {
			let _ = session.service.cancel().await;
		}
	}

	pub async fn ensure_connected(&self) -> Result<(), String> {
		if self.stub.is_some() {
			return Ok(());
		}
		self.peer().await.map(|_| ())
	}

	pub async fn has_tool(&self, name: &str) -> bool {
		let present = if let Some(stub) = &self.stub {
			stub.tools().contains(name)
		} else {
			let Ok((_, tools)) = self.peer().await else {
				return false;
			};
			tools.contains(name)
		};
		if !present {
			self.note_missing(name);
		}
		present
	}

	fn note_missing(&self, name: &str) {
		if let Ok(mut missing) = self.missing.lock()
			&& missing.insert(name.to_owned())
		{
			tracing::warn!(tool = name, "the backend doesn't offer this tool yet");
		}
	}

	pub fn missing(&self) -> Vec<String> {
		let mut names: Vec<String> = self
			.missing
			.lock()
			.map(|missing| missing.iter().cloned().collect())
			.unwrap_or_default();
		names.sort();
		names
	}

	pub async fn call(&self, name: &str, arguments: Value) -> Result<Value, CallFailure> {
		if let Some(stub) = &self.stub {
			if !stub.tools().contains(name) {
				self.note_missing(name);
				return Err(CallFailure::Missing(name.to_owned()));
			}
			return stub.call(name, arguments);
		}
		let arguments = match arguments {
			Value::Object(map) => map,
			_ => serde_json::Map::new()
		};
		let mut last = String::new();
		for attempt in 0..=RECONNECT_WAITS.len() {
			let (peer, tools) = match self.peer().await {
				Ok(peer) => peer,
				Err(error) => {
					last = error;
					if let Some(wait) = RECONNECT_WAITS.get(attempt) {
						sleep(*wait).await;
					}
					continue;
				}
			};
			if !tools.contains(name) {
				self.note_missing(name);
				return Err(CallFailure::Missing(name.to_owned()));
			}
			let params = CallToolRequestParams::new(name.to_owned())
				.with_arguments(arguments.clone());
			match peer.call_tool(params).await {
				Ok(result) => {
					let text = text_of(&result);
					if result.is_error == Some(true) {
						return Err(CallFailure::Tool(tool_error(text)));
					}
					return Ok(serde_json::from_str(&text).unwrap_or(Value::String(text)));
				}
				Err(ServiceError::McpError(error))
					if error.message.starts_with(NO_TOOL) =>
				{
					self.note_missing(name);
					return Err(CallFailure::Missing(name.to_owned()));
				}
				Err(ServiceError::McpError(error)) => {
					return Err(CallFailure::Tool(ToolError {
						status: 0,
						code: "mcp_error".to_owned(),
						retry_after: None,
						text: error.message.to_string()
					}));
				}
				Err(error) => {
					last = error.to_string();
					tracing::warn!(tool = name, error = %last, "the MCP call failed, reconnecting");
					self.reset().await;
					if let Some(wait) = RECONNECT_WAITS.get(attempt) {
						sleep(*wait).await;
					}
				}
			}
		}
		Err(CallFailure::Connection(last))
	}

	pub async fn close(&self) { self.reset().await; }
}
