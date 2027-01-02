use std::{
	collections::{HashMap, HashSet},
	sync::{
		Arc, Mutex as StdMutex,
		atomic::{AtomicBool, Ordering},
	},
	time::{Duration, Instant},
};

use reqwest::{
	Client,
	header::{HeaderName, HeaderValue},
};
use rmcp::{
	Peer, RoleClient, ServiceError, ServiceExt,
	model::{CallToolRequestParams, CallToolResult},
	service::RunningService,
	transport::{
		StreamableHttpClientTransport,
		streamable_http_client::StreamableHttpClientTransportConfig,
	},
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
const RELIST_GAP: Duration = Duration::from_secs(30);
pub const REQUIRED_TOOLS: &[&str] = &[
	"start_support_agent_turn",
	"end_support_agent_turn",
	"get_support_agent_ticket",
	"support_agent_reply",
];
pub const TOKEN_HINT: &str = "give the worker's API token the support_agent scope and the \
	 SUPPORT_AGENT permission, then restart the worker";

#[derive(Debug, Clone)]
pub struct ToolError {
	pub status: u16,
	pub code: String,
	pub retry_after: Option<Duration>,
	pub text: String,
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
	Connection(String),
}

#[derive(Debug, Deserialize)]
struct Failure {
	#[serde(default)]
	status: u16,
	#[serde(default)]
	error: String,
}

#[derive(Debug, Default, Deserialize)]
struct ErrorBody {
	#[serde(default)]
	error: String,
	#[serde(default)]
	retry_after: Option<u64>,
}

struct Session {
	service: RunningService<RoleClient, ()>,
	tools: HashSet<String>,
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
	stub: Option<Arc<dyn Stub>>,
	stale: AtomicBool,
	relisted: StdMutex<Option<Instant>>,
}

pub fn lacking(tools: &HashSet<String>) -> Vec<&'static str> {
	REQUIRED_TOOLS
		.iter()
		.copied()
		.filter(|tool| !tools.contains(*tool))
		.collect()
}

pub fn refused(error: &str) -> bool {
	["Auth required", "Insufficient scope", "401", "403"]
		.iter()
		.any(|sign| error.contains(sign))
}

async fn list(peer: &Peer<RoleClient>) -> Result<HashSet<String>, String> {
	Ok(peer
		.list_all_tools()
		.await
		.map_err(|error| error.to_string())?
		.into_iter()
		.map(|tool| tool.name.to_string())
		.collect())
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
		text,
	}
}

impl Backend {
	pub fn new(
		http: Client,
		base: &str,
		token: &Secret,
		run_id: Uuid,
	) -> Result<Self, String> {
		let mut headers = HashMap::new();
		headers.insert(
			HeaderName::from_static(TOKEN_HEADER),
			header_value(token.expose())?,
		);
		headers.insert(
			HeaderName::from_static(RUN_HEADER),
			header_value(&run_id.to_string())?,
		);
		Ok(Self {
			url: format!("{base}/mcp"),
			http,
			headers,
			session: Mutex::new(None),
			missing: StdMutex::new(HashSet::new()),
			stub: None,
			stale: AtomicBool::new(false),
			relisted: StdMutex::new(None),
		})
	}

	pub fn stubbed(http: Client, stub: Arc<dyn Stub>) -> Self {
		Self {
			url: String::new(),
			http,
			headers: HashMap::new(),
			session: Mutex::new(None),
			missing: StdMutex::new(HashSet::new()),
			stub: Some(stub),
			stale: AtomicBool::new(false),
			relisted: StdMutex::new(None),
		}
	}

	fn listed(&self, tools: &HashSet<String>) {
		if let Ok(mut missing) = self.missing.lock() {
			missing.retain(|name| !tools.contains(name));
		}
		let lacking = lacking(tools);
		if lacking.is_empty() {
			tracing::debug!(tools = tools.len(), "read the support MCP tool list");
		} else {
			tracing::error!(
				tools = tools.len(),
				missing = lacking.join(", "),
				"the backend doesn't offer the agent tools to this token: {TOKEN_HINT}"
			);
		}
	}

	async fn connect(&self) -> Result<Session, String> {
		let config = StreamableHttpClientTransportConfig::with_uri(self.url.clone())
			.custom_headers(self.headers.clone())
			.max_json_response_size(MAX_RESPONSE);
		let transport =
			StreamableHttpClientTransport::with_client(self.http.clone(), config);
		let service = ().serve(transport).await.map_err(|error| error.to_string())?;
		let tools = list(service.peer()).await?;
		tracing::info!(tools = tools.len(), "connected to the support MCP server");
		self.listed(&tools);
		Ok(Session { service, tools })
	}

	async fn peer(&self) -> Result<(Peer<RoleClient>, HashSet<String>), String> {
		let mut session = self.session.lock().await;
		if self.stale.swap(false, Ordering::Relaxed)
			&& let Some(current) = session.as_mut()
		{
			match list(current.service.peer()).await {
				Ok(tools) => {
					self.listed(&tools);
					current.tools = tools;
				}
				Err(error) => {
					tracing::warn!(%error, "couldn't read the MCP tool list again, reconnecting");
					if let Some(old) = session.take() {
						let _ = old.service.cancel().await;
					}
				}
			}
		}
		if session.is_none() {
			*session = Some(self.connect().await?);
		}
		let session = session.as_ref().ok_or("no session")?;
		Ok((session.service.peer().clone(), session.tools.clone()))
	}

	pub async fn relist(&self) -> Result<HashSet<String>, String> {
		if let Some(stub) = &self.stub {
			return Ok(stub.tools().clone());
		}
		if let Ok(mut relisted) = self.relisted.lock() {
			*relisted = Some(Instant::now());
		}
		self.stale.store(true, Ordering::Relaxed);
		self.peer().await.map(|(_, tools)| tools)
	}

	pub async fn offered(&self) -> Option<HashSet<String>> {
		if let Some(stub) = &self.stub {
			return Some(stub.tools().clone());
		}
		self.peer().await.ok().map(|(_, tools)| tools)
	}

	pub fn note_denied(&self) {
		if let Ok(mut relisted) = self.relisted.lock() {
			if relisted.is_some_and(|at| at.elapsed() < RELIST_GAP) {
				return;
			}
			*relisted = Some(Instant::now());
		}
		self.stale.store(true, Ordering::Relaxed);
	}

	async fn reset(&self) {
		if let Some(session) = self.session.lock().await.take() {
			let _ = session.service.cancel().await;
		}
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
			_ => serde_json::Map::new(),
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
						let error = tool_error(text);
						if matches!(error.status, 401 | 403) {
							self.note_denied();
						}
						return Err(CallFailure::Tool(error));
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
						text: error.message.to_string(),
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

	/// One try on the open session. It never reconnects, so a lost call can't
	/// disturb the turn's own calls. Only a refusal from the tool is an error.
	pub async fn send_once(&self, name: &str, arguments: Value) -> Result<(), ToolError> {
		if let Some(stub) = &self.stub {
			if stub.tools().contains(name)
				&& let Err(CallFailure::Tool(error)) = stub.call(name, arguments)
			{
				return Err(error);
			}
			return Ok(());
		}
		let peer = match self.session.lock().await.as_ref() {
			Some(session) if session.tools.contains(name) => {
				session.service.peer().clone()
			}
			_ => return Ok(()),
		};
		if let Value::Object(arguments) = arguments {
			let params =
				CallToolRequestParams::new(name.to_owned()).with_arguments(arguments);
			match peer.call_tool(params).await {
				Ok(result) if result.is_error == Some(true) => {
					return Err(tool_error(text_of(&result)));
				}
				Ok(_) => {}
				Err(error) => {
					tracing::debug!(tool = name, %error, "a one-off call failed");
				}
			}
		}
		Ok(())
	}

	pub async fn close(&self) {
		self.reset().await;
	}
}
