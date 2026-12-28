mod agent;
mod anthropic;
mod backend;
mod config;
mod eval;
mod events;
mod keepalive;
mod media;
mod mods;
mod persona;
mod render;
mod repos;
mod scheduler;
mod sentry;
mod spark;
mod stream;
mod tools;
mod turn;

use std::{
	collections::HashSet, env, io::stderr, process::ExitCode, sync::Arc, time::Duration,
};

use reqwest::{Client, StatusCode};
use serde_json::Value;
use tokio::{sync::watch, time::sleep};
use tracing_subscriber::EnvFilter;
use uuid::Uuid;

use crate::{
	agent::Agent,
	anthropic::Anthropic,
	backend::{Backend, RUN_HEADER, TOKEN_HEADER, TOKEN_HINT},
	config::Config,
	scheduler::Scheduler,
};

const TOOL_CHECK: Duration = Duration::from_mins(5);

async fn stop_signal() {
	#[cfg(unix)]
	{
		use tokio::signal::unix::{SignalKind, signal};
		match signal(SignalKind::terminate()) {
			Ok(mut terminate) => {
				tokio::select! {
					_ = tokio::signal::ctrl_c() => {}
					_ = terminate.recv() => {}
				}
			}
			Err(_) => {
				let _ = tokio::signal::ctrl_c().await;
			}
		}
	}
	#[cfg(windows)]
	{
		use tokio::signal::windows::ctrl_break;
		match ctrl_break() {
			Ok(mut brk) => {
				tokio::select! {
					_ = tokio::signal::ctrl_c() => {}
					_ = brk.recv() => {}
				}
			}
			Err(_) => {
				let _ = tokio::signal::ctrl_c().await;
			}
		}
	}
	#[cfg(not(any(unix, windows)))]
	{
		let _ = tokio::signal::ctrl_c().await;
	}
}

async fn probe(agent: &Agent) -> Result<(), String> {
	let url = format!("{}/v1/agent/support/work", agent.config.backend_url);
	let response = match agent
		.http
		.get(&url)
		.header(TOKEN_HEADER, agent.config.token.expose())
		.header(RUN_HEADER, agent.run_id.to_string())
		.send()
		.await
	{
		Ok(response) => response,
		Err(error) => {
			tracing::warn!(error = %error.without_url(), "couldn't reach the backend yet");
			return Ok(());
		}
	};
	let status = response.status();
	if status.is_success() {
		return Ok(());
	}
	let message = response
		.json::<Value>()
		.await
		.ok()
		.and_then(|body| {
			body.get("message")
				.and_then(Value::as_str)
				.map(str::to_owned)
		})
		.unwrap_or_default();
	match status {
		StatusCode::FORBIDDEN if message.contains("is off") => {
			tracing::warn!(
				"the support agent is off in the backend settings; turns start once it's on"
			);
			Ok(())
		}
		StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(format!(
			"the backend refused the worker's token ({status}: {message}); {TOKEN_HINT}"
		)),
		_ => {
			tracing::warn!(%status, "the backend's work list answered with an error");
			Ok(())
		}
	}
}

async fn check_tools(agent: &Agent) -> Result<(), String> {
	probe(agent).await?;
	let offered = match agent.backend.relist().await {
		Ok(offered) => offered,
		Err(error) if backend::refused(&error) => {
			return Err(format!(
				"the backend's MCP server refused the worker's token ({error}); {TOKEN_HINT}"
			));
		}
		Err(error) => {
			tracing::warn!(%error, "couldn't reach the MCP server yet, retrying on the first call");
			return Ok(());
		}
	};
	let lacking = backend::lacking(&offered);
	if !lacking.is_empty() {
		return Err(format!(
			"the backend offers this token {} tools and none of {}; {TOKEN_HINT}",
			offered.len(),
			lacking.join(", ")
		));
	}
	for tool in tools::BACKEND_TOOLS {
		agent.backend.has_tool(tool).await;
	}
	Ok(())
}

async fn watch_tools(agent: Arc<Agent>, mut shutdown: watch::Receiver<bool>) {
	loop {
		tokio::select! {
			() = sleep(TOOL_CHECK) => {}
			_ = shutdown.changed() => return
		}
		if let Err(error) = agent.backend.relist().await {
			if backend::refused(&error) {
				tracing::error!(%error, "the MCP server refused the worker's token: {TOKEN_HINT}");
			} else {
				tracing::warn!(%error, "couldn't read the MCP tool list");
			}
		}
	}
}

#[tokio::main]
async fn main() -> ExitCode {
	let args: Vec<String> = env::args().skip(1).collect();
	let evaluating = args.first().is_some_and(|command| command == "eval");
	let filter = EnvFilter::try_from_env("SUPPORT_AGENT_LOG")
		.unwrap_or_else(|_| EnvFilter::new(if evaluating { "warn" } else { "info" }));
	if evaluating {
		tracing_subscriber::fmt()
			.with_env_filter(filter)
			.with_writer(stderr)
			.init();
	} else {
		tracing_subscriber::fmt().with_env_filter(filter).init();
	}
	if rustls::crypto::ring::default_provider()
		.install_default()
		.is_err()
	{
		tracing::error!("couldn't set up TLS");
		return ExitCode::FAILURE;
	}
	if evaluating {
		return eval::main(&args[1..]).await;
	}
	let config = match Config::from_env() {
		Ok(config) => config,
		Err(error) => {
			tracing::error!(%error, "the configuration isn't valid");
			return ExitCode::FAILURE;
		}
	};
	let http = match Client::builder()
		.connect_timeout(Duration::from_secs(15))
		.build()
	{
		Ok(http) => http,
		Err(error) => {
			tracing::error!(error = %error.without_url(), "couldn't build the HTTP client");
			return ExitCode::FAILURE;
		}
	};
	let run_id = Uuid::now_v7();
	let backend =
		match Backend::new(http.clone(), &config.backend_url, &config.token, run_id) {
			Ok(backend) => backend,
			Err(error) => {
				tracing::error!(%error, "couldn't set up the backend client");
				return ExitCode::FAILURE;
			}
		};
	let anthropic = Anthropic::new(
		http.clone(),
		config.anthropic_url.clone(),
		config.keys.clone(),
	);
	let agent = Arc::new(Agent::new(config, backend, anthropic, http.clone(), run_id));
	tracing::info!(
		%run_id,
		keys = agent.config.keys.len(),
		concurrency = agent.config.concurrency,
		only_tickets = agent.config.tickets.as_ref().map(HashSet::len),
		"support agent starting"
	);
	if let Err(error) = check_tools(&agent).await {
		tracing::error!("{error}");
		return ExitCode::FAILURE;
	}

	let (stop, stopped) = watch::channel(false);
	let (stream_up, stream_state) = watch::channel(false);
	let scheduler = Arc::new(Scheduler::new(agent.config.tickets.clone()));
	let events = tokio::spawn(events::run(
		agent.clone(),
		scheduler.clone(),
		http,
		run_id,
		stopped.clone(),
		stream_up,
	));
	let poll = tokio::spawn(events::poll(
		agent.clone(),
		scheduler.clone(),
		stopped.clone(),
		stream_state,
	));
	let keepalive = tokio::spawn(keepalive::run(agent.clone(), stopped.clone()));
	let library = tokio::spawn(agent::library(agent.clone(), stopped.clone()));
	let tool_watch = tokio::spawn(watch_tools(agent.clone(), stopped.clone()));
	let repos = tokio::spawn(repos::warm(agent.clone(), stopped.clone()));
	let turns = tokio::spawn(scheduler::run(agent.clone(), scheduler, stopped));

	stop_signal().await;
	tracing::info!("stopping");
	let _ = stop.send(true);
	let _ = events.await;
	let _ = poll.await;
	let _ = keepalive.await;
	let _ = library.await;
	let _ = tool_watch.await;
	repos.abort();
	let _ = repos.await;
	let _ = turns.await;
	agent.backend.close().await;
	let missing = agent.backend.missing();
	if !missing.is_empty() {
		tracing::info!(
			tools = missing.join(", "),
			"backend tools that weren't available"
		);
	}
	tracing::info!("stopped");
	ExitCode::SUCCESS
}
