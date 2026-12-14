mod agent;
mod anthropic;
mod backend;
mod config;
mod eval;
mod events;
mod keepalive;
mod mods;
mod persona;
mod render;
mod repos;
mod scheduler;
mod sentry;
mod spark;
mod tools;
mod turn;

use std::{
	collections::HashSet,
	env,
	io::stderr,
	process::ExitCode,
	sync::Arc,
	time::Duration
};

use reqwest::Client;
use tokio::sync::watch;
use tracing_subscriber::EnvFilter;
use uuid::Uuid;

use crate::{
	agent::Agent,
	anthropic::Anthropic,
	backend::Backend,
	config::Config,
	scheduler::Scheduler
};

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

async fn check_tools(agent: &Agent) {
	if let Err(error) = agent.backend.ensure_connected().await {
		tracing::warn!(%error, "couldn't reach the MCP server yet, retrying on the first call");
		return;
	}
	for tool in tools::BACKEND_TOOLS {
		agent.backend.has_tool(tool).await;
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
		config.keys.clone()
	);
	let agent = Arc::new(Agent::new(config, backend, anthropic, http.clone(), run_id));
	tracing::info!(
		%run_id,
		keys = agent.config.keys.len(),
		concurrency = agent.config.concurrency,
		only_tickets = agent.config.tickets.as_ref().map(HashSet::len),
		"support agent starting"
	);
	check_tools(&agent).await;

	let (stop, stopped) = watch::channel(false);
	let scheduler = Arc::new(Scheduler::new(agent.config.tickets.clone()));
	let events = tokio::spawn(events::run(
		agent.clone(),
		scheduler.clone(),
		http,
		run_id,
		stopped.clone()
	));
	let poll = tokio::spawn(events::poll(
		agent.clone(),
		scheduler.clone(),
		stopped.clone()
	));
	let keepalive = tokio::spawn(keepalive::run(agent.clone(), stopped.clone()));
	let library = tokio::spawn(agent::library(agent.clone(), stopped.clone()));
	let repos = tokio::spawn(repos::warm(agent.clone(), stopped.clone()));
	let turns = tokio::spawn(scheduler::run(agent.clone(), scheduler, stopped));

	stop_signal().await;
	tracing::info!("stopping");
	let _ = stop.send(true);
	let _ = events.await;
	let _ = poll.await;
	let _ = keepalive.await;
	let _ = library.await;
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
