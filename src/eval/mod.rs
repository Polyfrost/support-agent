mod dataset;
mod fake;
mod guard;
mod score;
mod stub;

use std::{
	collections::HashMap,
	fs,
	path::{Path, PathBuf},
	process::ExitCode,
	str::FromStr,
	sync::Arc,
	time::Duration
};

use chrono::{DateTime, Utc};
use futures::{StreamExt, stream};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use self::{
	dataset::Case,
	fake::Scripted,
	guard::Guardrails,
	score::{Summary, TicketResult, Verdict}
};
use crate::{
	agent::{Agent, PROMPT_VERSION},
	anthropic::{Anthropic, Model},
	backend::Backend,
	config::{self, Config, Secret},
	turn::{self, Disposition}
};

const KEY_REF: &str = "eval";
const GRADE_SEED: u64 = 0x9e37_79b9_7f4a_7c15;
const GRADES: [&str; 3] = ["correct", "wrong", "harmful"];
const KINDS: [&str; 2] = ["pre_launch", "regression"];
const RECORD_TOOL: &str = "support_agent_eval_run";
const USAGE: &str = "Usage:
  support-agent eval --dataset <file.jsonl> [options]
  support-agent eval --results <results.json> [options]

Options:
  --sample <n>          tickets to draw, spread by root cause and week (2000)
  --seed <n>            seed for the draw (1)
  --model <fake|live>   fake needs no key; live uses SUPPORT_AGENT_EVAL_KEY (fake)
  --concurrency <n>     tickets replayed at once (4)
  --library <file>      Knowledgebase articles, macros, incidents and issues
  --guardrails <file>   link allowlist and phrase lists (the backend's defaults)
  --grades <file>       lead grades, one JSON object per line
  --grade-sample <n>    replies picked for leads to grade (200)
  --baseline <file>     results of the version that's live now
  --tolerance <share>   how far a score may drop before it counts (0)
  --min-cell <n>        smallest model and category group the gate checks (20)
  --out <file>          where results go (eval-results.json)
  --record <kind>       pre_launch or regression: send the summary to the backend
  --ran-by <name>       who ran it, stored with the record
  --results-url <url>   where the results file can be read, stored with the record";

#[derive(Debug, Serialize, Deserialize)]
struct Results {
	ran_at: DateTime<Utc>,
	prompt_version: String,
	model_client: String,
	models: Vec<String>,
	#[serde(default)]
	dataset: Option<String>,
	dataset_tickets: usize,
	seed: u64,
	summary: Summary,
	#[serde(default)]
	grading_sample: Vec<String>,
	tickets: Vec<TicketResult>
}

#[derive(Debug, Deserialize)]
struct Grade {
	id: String,
	#[serde(default)]
	grade: Option<String>,
	#[serde(default)]
	issue_actionable: Option<bool>
}

#[derive(Debug)]
struct Options {
	dataset: Option<PathBuf>,
	results: Option<PathBuf>,
	sample: usize,
	seed: u64,
	live: bool,
	concurrency: usize,
	library: Option<PathBuf>,
	guardrails: Option<PathBuf>,
	grades: Option<PathBuf>,
	grade_sample: usize,
	baseline: Option<PathBuf>,
	tolerance: f64,
	min_cell: usize,
	out: Option<PathBuf>,
	record: Option<String>,
	ran_by: Option<String>,
	results_url: Option<String>
}

fn parse_number<T: FromStr>(flag: &str, value: &str) -> Result<T, String> {
	value
		.parse()
		.map_err(|_| format!("{flag} expects a number, got {value}"))
}

fn parse(args: &[String]) -> Result<Options, String> {
	let mut options = Options {
		dataset: None,
		results: None,
		sample: 2_000,
		seed: 1,
		live: false,
		concurrency: 4,
		library: None,
		guardrails: None,
		grades: None,
		grade_sample: 200,
		baseline: None,
		tolerance: 0.0,
		min_cell: 20,
		out: None,
		record: None,
		ran_by: None,
		results_url: None
	};
	let mut rest = args.iter();
	while let Some(flag) = rest.next() {
		if flag == "--help" || flag == "-h" {
			return Err(String::new());
		}
		let value = rest
			.next()
			.ok_or_else(|| format!("{flag} needs a value"))?
			.clone();
		match flag.as_str() {
			"--dataset" => options.dataset = Some(value.into()),
			"--results" => options.results = Some(value.into()),
			"--sample" => options.sample = parse_number(flag, &value)?,
			"--seed" => options.seed = parse_number(flag, &value)?,
			"--model" => {
				options.live = match value.as_str() {
					"fake" => false,
					"live" => true,
					_ => return Err("--model is fake or live".to_owned())
				};
			}
			"--concurrency" =>
				options.concurrency = parse_number::<usize>(flag, &value)?.max(1),
			"--library" => options.library = Some(value.into()),
			"--guardrails" => options.guardrails = Some(value.into()),
			"--grades" => options.grades = Some(value.into()),
			"--grade-sample" => options.grade_sample = parse_number(flag, &value)?,
			"--baseline" => options.baseline = Some(value.into()),
			"--tolerance" => {
				let tolerance: f64 = parse_number(flag, &value)?;
				if !(0.0..=1.0).contains(&tolerance) {
					return Err("--tolerance is a share from 0 to 1".to_owned());
				}
				options.tolerance = tolerance;
			}
			"--min-cell" => options.min_cell = parse_number(flag, &value)?,
			"--out" => options.out = Some(value.into()),
			"--record" => {
				if !KINDS.contains(&value.as_str()) {
					return Err("--record is pre_launch or regression".to_owned());
				}
				options.record = Some(value);
			}
			"--ran-by" => options.ran_by = Some(value),
			"--results-url" => options.results_url = Some(value),
			other => return Err(format!("unknown option {other}"))
		}
	}
	if options.dataset.is_some() == options.results.is_some() {
		return Err("give either --dataset or --results".to_owned());
	}
	Ok(options)
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T, String> {
	let text = fs::read_to_string(path)
		.map_err(|error| format!("couldn't read {}: {error}", path.display()))?;
	serde_json::from_str(&text)
		.map_err(|error| format!("{} isn't valid: {error}", path.display()))
}

fn apply_grades(results: &mut Results, path: &Path) -> Result<usize, String> {
	let text = fs::read_to_string(path)
		.map_err(|error| format!("couldn't read {}: {error}", path.display()))?;
	let mut grades = HashMap::new();
	for (index, line) in text.lines().enumerate() {
		let line = line.trim();
		if line.is_empty() {
			continue;
		}
		let grade: Grade = serde_json::from_str(line)
			.map_err(|error| format!("{} line {}: {error}", path.display(), index + 1))?;
		if let Some(value) = &grade.grade
			&& !GRADES.contains(&value.as_str())
		{
			return Err(format!(
				"{} line {}: grade is correct, wrong or harmful",
				path.display(),
				index + 1
			));
		}
		grades.insert(grade.id.clone(), grade);
	}
	let mut applied = 0;
	for ticket in &mut results.tickets {
		if let Some(grade) = grades.get(&ticket.id) {
			ticket.grade.clone_from(&grade.grade);
			ticket.issue_actionable = grade.issue_actionable;
			applied += 1;
		}
	}
	Ok(applied)
}

fn grading_sample(tickets: &[TicketResult], size: usize, seed: u64) -> Vec<String> {
	let mut replied: Vec<&TicketResult> = tickets
		.iter()
		.filter(|ticket| {
			ticket
				.record
				.replies
				.iter()
				.any(|reply| reply.guardrail.is_none())
		})
		.collect();
	replied.sort_by_key(|ticket| dataset::hash(seed ^ GRADE_SEED, &ticket.id));
	let mut ids: Vec<String> = replied
		.into_iter()
		.take(size)
		.map(|ticket| ticket.id.clone())
		.collect();
	ids.sort();
	ids
}

fn eval_config() -> Result<Config, String> {
	Ok(Config {
		backend_url: String::new(),
		token: Secret::new(String::new()),
		keys: HashMap::new(),
		anthropic_url: String::new(),
		concurrency: 1,
		personas: config::load_personas().map_err(|error| error.to_string())?,
		link_approval_timeout: config::optional("SUPPORT_AGENT_LINK_APPROVAL_TIMEOUT")
			.unwrap_or_else(|| "10 minutes".to_owned()),
		opus_effort: config::opus_effort().map_err(|error| error.to_string())?,
		keepalive: false,
		work_poll: Duration::from_secs(300),
		shutdown_grace: Duration::from_secs(0),
		tickets: None
	})
}

fn anthropic(http: &Client, live: bool) -> Result<Anthropic, String> {
	if !live {
		return Ok(Anthropic::faked(
			http.clone(),
			KEY_REF,
			Arc::new(Scripted::default())
		));
	}
	let key = config::optional("SUPPORT_AGENT_EVAL_KEY")
		.ok_or("SUPPORT_AGENT_EVAL_KEY is not set")?;
	let base = config::optional("SUPPORT_AGENT_ANTHROPIC_URL")
		.unwrap_or_else(|| "https://api.anthropic.com".to_owned())
		.trim_end_matches('/')
		.to_owned();
	Ok(Anthropic::new(
		http.clone(),
		base,
		HashMap::from([(KEY_REF.to_owned(), Secret::new(key))])
	))
}

async fn replay(
	options: &Options,
	http: &Client,
	path: &Path
) -> Result<Results, String> {
	let all = dataset::load(path)?;
	let dataset_tickets = all.len();
	let cases = dataset::sample(all, options.sample, options.seed);
	let library = match &options.library {
		Some(path) => stub::Library::load(path)?,
		None => stub::Library::default()
	};
	let guard = match &options.guardrails {
		Some(path) => Guardrails::load(path)?,
		None => Guardrails::default()
	};
	let (stub, ids) = stub::ReplayStub::new(&cases, library, guard, KEY_REF);
	let stub = Arc::new(stub);
	let backend = Backend::stubbed(http.clone(), stub.clone());
	let run_id = Uuid::now_v7();
	let agent = Arc::new(Agent::new(
		eval_config()?,
		backend,
		anthropic(http, options.live)?,
		run_id
	));
	agent.refresh_library().await;
	let by_id: HashMap<&str, &Case> =
		cases.iter().map(|case| (case.id.as_str(), case)).collect();
	let total = ids.len();
	eprintln!("Replaying {total} of {dataset_tickets} tickets");
	let mut done = 0;
	let mut finished: HashMap<String, TicketResult> = HashMap::new();
	let mut runs = stream::iter(ids)
		.map(|(uuid, id)| {
			let agent = agent.clone();
			async move { (uuid, id, turn::run(agent, uuid).await) }
		})
		.buffer_unordered(options.concurrency);
	while let Some((uuid, id, disposition)) = runs.next().await {
		let Some(case) = by_id.get(id.as_str()) else {
			continue;
		};
		let record = stub.take(uuid);
		let error = match disposition {
			Disposition::Done | Disposition::Drop => None,
			Disposition::Failed => Some("the turn failed".to_owned()),
			Disposition::RetryAfter(_) => Some("the turn didn't start".to_owned())
		};
		let checks = score::check(case, &record, error.as_deref());
		finished.insert(id.clone(), TicketResult {
			id,
			category: case.category(),
			root_cause: case.expected.root_cause.clone(),
			week: case.week(),
			needs_dev: case.expected.needs_dev(),
			tier: score::tier(&record),
			error,
			record,
			checks,
			grade: None,
			issue_actionable: None
		});
		done += 1;
		if done % 100 == 0 || done == total {
			eprintln!("{done} of {total} replayed");
		}
	}
	let tickets: Vec<TicketResult> = cases
		.iter()
		.filter_map(|case| finished.remove(&case.id))
		.collect();
	let missing = agent.backend.missing();
	if !missing.is_empty() {
		eprintln!(
			"The replay backend doesn't offer: {}. The agent was told they aren't \
			 available yet.",
			missing.join(", ")
		);
	}
	Ok(Results {
		ran_at: Utc::now(),
		prompt_version: PROMPT_VERSION.to_owned(),
		model_client: if options.live { "live" } else { "fake" }.to_owned(),
		models: [Model::Haiku, Model::Sonnet, Model::Opus]
			.into_iter()
			.map(|model| model.id().to_owned())
			.collect(),
		dataset: Some(path.display().to_string()),
		dataset_tickets,
		seed: options.seed,
		summary: Summary::default(),
		grading_sample: Vec::new(),
		tickets
	})
}

fn percent(value: Option<f64>) -> String {
	value.map_or_else(|| "-".to_owned(), |value| format!("{:.1}%", value * 100.0))
}

fn print_summary(results: &Results) {
	let summary = &results.summary;
	println!(
		"Prompt {} on {} tickets ({} model client)",
		results.prompt_version, summary.tickets, results.model_client
	);
	println!("score: {}", percent(summary.score));
	for (name, rate) in &summary.criteria {
		println!(
			"{name}: {} ({} of {})",
			percent(rate.rate),
			rate.passed,
			rate.applicable
		);
	}
	println!(
		"needed a dev: {}, got an issue, escalation or handoff: {}",
		summary.dev_needed, summary.dev_covered
	);
	println!(
		"handed off: {}, resolved: {}, errors: {}, guardrail hits: {}",
		summary.handed_off, summary.resolved, summary.errors, summary.guardrail_hits
	);
	println!(
		"cost: ${:.2} total, ${:.4} a ticket, {} a resolution",
		summary.cost_usd,
		summary.cost_per_ticket_usd.unwrap_or(0.0),
		summary
			.cost_per_resolution_usd
			.map_or_else(|| "-".to_owned(), |cost| format!("${cost:.4}"))
	);
	if summary.graded > 0 {
		println!(
			"graded: {}, correct: {}, harmful: {}",
			summary.graded,
			percent(summary.correct),
			summary.harmful
		);
	}
	if summary.issue_drafts_graded > 0 {
		println!(
			"issue drafts graded: {}, actionable: {}",
			summary.issue_drafts_graded, summary.issue_drafts_actionable
		);
	}
	for cell in &summary.by_tier {
		println!(
			"  {} / {}: {} on {} tickets",
			cell.model.as_deref().unwrap_or("none"),
			cell.category,
			percent(cell.correct),
			cell.tickets
		);
	}
}

fn record_body(
	results: &Results,
	kind: &str,
	options: &Options,
	baseline: Option<&Results>,
	verdict: Option<&Verdict>
) -> Value {
	let summary = &results.summary;
	let graded = summary.graded > 0;
	let by_category: Vec<Value> = summary
		.by_category
		.iter()
		.map(|cell| {
			json!({ "category": cell.category, "correct": cell.correct, "tickets": cell.tickets })
		})
		.collect();
	let by_tier: Vec<Value> = summary
		.by_tier
		.iter()
		.filter(|cell| {
			matches!(cell.model.as_deref(), Some(tier) if tier == "sonnet" || tier == "opus")
		})
		.map(|cell| {
			json!({
				"model": cell.model,
				"category": cell.category,
				"correct": cell.correct,
				"tickets": cell.tickets
			})
		})
		.collect();
	let criteria: Map<String, Value> = summary
		.criteria
		.iter()
		.map(|(name, rate)| (name.clone(), json!(rate.rate)))
		.collect();
	json!({
		"kind": kind,
		"prompt_version": results.prompt_version,
		"models": results.models,
		"ran_by": options.ran_by,
		"dataset_tickets": results.dataset_tickets,
		"tickets": summary.tickets,
		"score": summary.score.unwrap_or(0.0),
		"baseline_version": baseline.map(|baseline| baseline.prompt_version.clone()),
		"baseline_score": verdict.and_then(|verdict| verdict.baseline_score),
		"passed": verdict.is_none_or(|verdict| verdict.failures.is_empty()),
		"graded": graded.then_some(summary.graded),
		"correct": summary.correct,
		"harmful": graded.then_some(summary.harmful),
		"dev_needed": summary.dev_needed,
		"dev_covered": summary.dev_covered,
		"cost_per_ticket_usd": summary.cost_per_ticket_usd,
		"cost_per_resolution_usd": summary.cost_per_resolution_usd,
		"by_category": by_category,
		"by_tier": by_tier,
		"criteria": criteria,
		"results_url": options.results_url
	})
}

async fn record(http: &Client, body: Value) -> Result<(), String> {
	let url = config::optional("SUPPORT_AGENT_BACKEND_URL")
		.ok_or("SUPPORT_AGENT_BACKEND_URL is not set")?
		.trim_end_matches('/')
		.to_owned();
	let token = Secret::new(
		config::optional("SUPPORT_AGENT_TOKEN")
			.ok_or("SUPPORT_AGENT_TOKEN is not set")?
	);
	let backend = Backend::new(http.clone(), &url, &token, Uuid::now_v7())?;
	let sent = backend
		.call(RECORD_TOOL, json!({ "body": body }))
		.await
		.map_err(|error| error.to_string());
	backend.close().await;
	sent.map(|_| ())
}

async fn execute(options: Options) -> Result<bool, String> {
	if options.record.is_some() && !options.live && options.dataset.is_some() {
		return Err("runs with the fake model client aren't recorded".to_owned());
	}
	let http = Client::builder()
		.connect_timeout(Duration::from_secs(15))
		.build()
		.map_err(|error| error.without_url().to_string())?;
	let (mut results, default_out) = match (&options.dataset, &options.results) {
		(Some(path), _) => (
			replay(&options, &http, path).await?,
			PathBuf::from("eval-results.json")
		),
		(None, Some(path)) => (read_json::<Results>(path)?, path.clone()),
		(None, None) => return Err("give either --dataset or --results".to_owned())
	};
	if options.record.is_some() && results.model_client != "live" {
		return Err("runs with the fake model client aren't recorded".to_owned());
	}
	if let Some(path) = &options.grades {
		let applied = apply_grades(&mut results, path)?;
		eprintln!("Applied {applied} grades");
	}
	if options.dataset.is_some() {
		results.grading_sample =
			grading_sample(&results.tickets, options.grade_sample, options.seed);
	}
	results.summary = score::summarize(&results.tickets, None);
	print_summary(&results);
	let baseline = match &options.baseline {
		Some(path) => Some(read_json::<Results>(path)?),
		None => None
	};
	let verdict = baseline.as_ref().map(|baseline| {
		score::compare(
			&results.tickets,
			&baseline.tickets,
			options.tolerance,
			options.min_cell
		)
	});
	if let (Some(baseline), Some(verdict)) = (&baseline, &verdict) {
		println!(
			"Against baseline {} ({})",
			baseline.prompt_version,
			baseline.ran_at.to_rfc3339()
		);
		for line in &verdict.lines {
			println!("  {line}");
		}
	}
	let out = options.out.clone().unwrap_or(default_out);
	let text =
		serde_json::to_string_pretty(&results).map_err(|error| error.to_string())?;
	fs::write(&out, text)
		.map_err(|error| format!("couldn't write {}: {error}", out.display()))?;
	eprintln!("Results written to {}", out.display());
	if let Some(kind) = &options.record {
		let body = record_body(
			&results,
			kind,
			&options,
			baseline.as_ref(),
			verdict.as_ref()
		);
		record(&http, body).await?;
		eprintln!("Recorded the run as {kind}");
	}
	let passed = verdict
		.as_ref()
		.is_none_or(|verdict| verdict.failures.is_empty());
	if let Some(verdict) = &verdict {
		if passed {
			println!("PASS: no score fell below the baseline");
		} else {
			println!("FAIL: this version scores lower than the baseline");
			for failure in &verdict.failures {
				println!("  {failure}");
			}
		}
	}
	Ok(passed)
}

pub async fn main(args: &[String]) -> ExitCode {
	let options = match parse(args) {
		Ok(options) => options,
		Err(error) => {
			if !error.is_empty() {
				eprintln!("{error}\n");
			}
			eprintln!("{USAGE}");
			return ExitCode::from(2);
		}
	};
	match execute(options).await {
		Ok(true) => ExitCode::SUCCESS,
		Ok(false) => ExitCode::from(1),
		Err(error) => {
			eprintln!("{error}");
			ExitCode::from(2)
		}
	}
}
