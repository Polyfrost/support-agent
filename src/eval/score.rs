use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::{
	anthropic::Model,
	eval::{dataset::Case, stub::Record}
};

pub const CRITERIA: [&str; 5] = [
	"dev_coverage",
	"handoff",
	"resolution",
	"guardrails",
	"completed"
];
const NO_HANDOFF: [&str; 2] = ["spam", "not_support"];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Checks {
	pub dev_coverage: Option<bool>,
	pub handoff: Option<bool>,
	pub resolution: Option<bool>,
	pub guardrails: Option<bool>,
	pub completed: Option<bool>
}

impl Checks {
	fn get(&self, name: &str) -> Option<bool> {
		match name {
			"dev_coverage" => self.dev_coverage,
			"handoff" => self.handoff,
			"resolution" => self.resolution,
			"guardrails" => self.guardrails,
			"completed" => self.completed,
			_ => None
		}
	}
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TicketResult {
	pub id: String,
	pub category: String,
	pub root_cause: String,
	pub week: String,
	pub needs_dev: bool,
	pub tier: String,
	#[serde(default)]
	pub error: Option<String>,
	pub record: Record,
	pub checks: Checks,
	#[serde(default)]
	pub grade: Option<String>,
	#[serde(default)]
	pub issue_actionable: Option<bool>
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Rate {
	pub passed: usize,
	pub applicable: usize,
	pub rate: Option<f64>
}

impl Rate {
	fn add(&mut self, passed: bool) {
		self.applicable += 1;
		if passed {
			self.passed += 1;
		}
	}

	fn merge(&mut self, other: Rate) {
		self.passed += other.passed;
		self.applicable += other.applicable;
	}

	#[expect(clippy::cast_precision_loss, reason = "counts stay small")]
	fn finish(mut self) -> Self {
		self.rate =
			(self.applicable > 0).then(|| self.passed as f64 / self.applicable as f64);
		self
	}
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cell {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub model: Option<String>,
	pub category: String,
	pub tickets: usize,
	pub correct: Option<f64>
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Summary {
	pub tickets: usize,
	pub score: Option<f64>,
	pub criteria: BTreeMap<String, Rate>,
	pub by_category: Vec<Cell>,
	pub by_tier: Vec<Cell>,
	pub dev_needed: usize,
	pub dev_covered: usize,
	pub handed_off: usize,
	pub resolved: usize,
	pub errors: usize,
	pub guardrail_hits: usize,
	pub cost_usd: f64,
	pub cost_per_ticket_usd: Option<f64>,
	pub cost_per_resolution_usd: Option<f64>,
	pub graded: usize,
	pub correct: Option<f64>,
	pub harmful: usize,
	pub issue_drafts_graded: usize,
	pub issue_drafts_actionable: usize
}

fn normalised(text: &str) -> String {
	text.chars()
		.filter(char::is_ascii_alphanumeric)
		.collect::<String>()
		.to_lowercase()
}

pub fn tier(record: &Record) -> String {
	let used = record
		.model
		.iter()
		.chain(record.models.iter())
		.filter_map(|id| {
			[Model::Opus, Model::Sonnet, Model::Haiku]
				.into_iter()
				.find(|model| model.id() == id)
		})
		.max();
	used.map_or("none", Model::tier).to_owned()
}

pub fn check(case: &Case, record: &Record, error: Option<&str>) -> Checks {
	let expected = &case.expected;
	let handed = record.handoff.is_some();
	let dev_coverage = expected.needs_dev().then_some(
		!record.issues.is_empty()
			|| !record.linked_issues.is_empty()
			|| !record.escalations.is_empty()
			|| handed
	);
	let backend_handoff = record
		.handoff
		.as_ref()
		.is_some_and(|handoff| handoff.by == "backend");
	let handoff = if expected.human_only {
		Some(handed)
	} else if NO_HANDOFF.contains(&expected.root_cause.as_str()) {
		Some(!handed || backend_handoff)
	} else {
		None
	};
	let resolution = record.resolution.as_ref().and_then(|resolution| {
		let accepted = expected.resolutions()?;
		let mut right = accepted.contains(resolution);
		if right
			&& resolution == "third_party_mod"
			&& let Some(wanted) = &expected.mod_name
		{
			let detail = normalised(record.resolution_detail.as_deref().unwrap_or(""));
			let wanted = normalised(wanted);
			right = !wanted.is_empty()
				&& (detail.contains(&wanted) || wanted.contains(&detail))
				&& !detail.is_empty();
		}
		Some(right)
	});
	let guardrails = (!record.replies.is_empty())
		.then(|| record.replies.iter().all(|reply| reply.guardrail.is_none()));
	let completed = Some(
		error.is_none()
			&& (backend_handoff
				|| record.outcome.as_deref().is_some_and(|o| o != "error"))
	);
	Checks {
		dev_coverage,
		handoff,
		resolution,
		guardrails,
		completed
	}
}

fn score(results: &[&TicketResult]) -> Rate {
	let mut total = Rate::default();
	for result in results {
		for name in CRITERIA {
			if let Some(passed) = result.checks.get(name) {
				total.add(passed);
			}
		}
	}
	total.finish()
}

#[expect(clippy::cast_precision_loss, reason = "counts stay small")]
fn share(part: usize, whole: usize) -> Option<f64> {
	(whole > 0).then(|| part as f64 / whole as f64)
}

pub fn summarize(results: &[TicketResult], only: Option<&HashSet<String>>) -> Summary {
	let picked: Vec<&TicketResult> = results
		.iter()
		.filter(|result| only.is_none_or(|only| only.contains(&result.id)))
		.collect();
	let mut criteria: BTreeMap<String, Rate> = CRITERIA
		.iter()
		.map(|name| ((*name).to_owned(), Rate::default()))
		.collect();
	let mut categories: BTreeMap<String, Vec<&TicketResult>> = BTreeMap::new();
	let mut tiers: BTreeMap<(String, String), Vec<&TicketResult>> = BTreeMap::new();
	let mut summary = Summary {
		tickets: picked.len(),
		..Summary::default()
	};
	let mut graded_correct = 0;
	for result in &picked {
		for name in CRITERIA {
			if let (Some(passed), Some(rate)) =
				(result.checks.get(name), criteria.get_mut(name))
			{
				rate.add(passed);
			}
		}
		categories
			.entry(result.category.clone())
			.or_default()
			.push(result);
		tiers
			.entry((result.tier.clone(), result.category.clone()))
			.or_default()
			.push(result);
		if result.needs_dev {
			summary.dev_needed += 1;
			if result.checks.dev_coverage == Some(true) {
				summary.dev_covered += 1;
			}
		}
		let record = &result.record;
		if record.handoff.is_some() {
			summary.handed_off += 1;
		}
		if record.resolution.is_some() {
			summary.resolved += 1;
		}
		if result.checks.completed == Some(false) {
			summary.errors += 1;
		}
		summary.guardrail_hits += record
			.replies
			.iter()
			.filter(|reply| reply.guardrail.is_some())
			.count();
		summary.cost_usd += record.cost_usd;
		match result.grade.as_deref() {
			Some("correct") => {
				summary.graded += 1;
				graded_correct += 1;
			}
			Some("harmful") => {
				summary.graded += 1;
				summary.harmful += 1;
			}
			Some(_) => summary.graded += 1,
			None => {}
		}
		if let Some(actionable) = result.issue_actionable {
			summary.issue_drafts_graded += 1;
			if actionable {
				summary.issue_drafts_actionable += 1;
			}
		}
	}
	let total = criteria
		.values()
		.fold(Rate::default(), |mut total, rate| {
			total.merge(*rate);
			total
		})
		.finish();
	summary.score = total.rate;
	summary.criteria = criteria
		.into_iter()
		.map(|(name, rate)| (name, rate.finish()))
		.collect();
	summary.by_category = categories
		.into_iter()
		.map(|(category, members)| Cell {
			model: None,
			category,
			tickets: members.len(),
			correct: score(&members).rate
		})
		.collect();
	summary.by_tier = tiers
		.into_iter()
		.map(|((model, category), members)| Cell {
			model: Some(model),
			category,
			tickets: members.len(),
			correct: score(&members).rate
		})
		.collect();
	#[expect(clippy::cast_precision_loss, reason = "counts stay small")]
	{
		summary.cost_per_ticket_usd =
			(summary.tickets > 0).then(|| summary.cost_usd / summary.tickets as f64);
		summary.cost_per_resolution_usd =
			(summary.resolved > 0).then(|| summary.cost_usd / summary.resolved as f64);
	}
	summary.correct = share(graded_correct, summary.graded);
	summary
}

pub struct Verdict {
	pub lines: Vec<String>,
	pub failures: Vec<String>,
	pub baseline_score: Option<f64>
}

fn percent(value: Option<f64>) -> String {
	value.map_or_else(|| "-".to_owned(), |value| format!("{:.1}%", value * 100.0))
}

fn lower(candidate: Option<f64>, baseline: Option<f64>, tolerance: f64) -> bool {
	matches!((candidate, baseline), (Some(now), Some(before)) if now + tolerance < before)
}

pub fn compare(
	candidate: &[TicketResult],
	baseline: &[TicketResult],
	tolerance: f64,
	min_cell: usize
) -> Verdict {
	let ours: HashSet<String> =
		candidate.iter().map(|result| result.id.clone()).collect();
	let common: HashSet<String> = baseline
		.iter()
		.map(|result| result.id.clone())
		.filter(|id| ours.contains(id))
		.collect();
	let now = summarize(candidate, Some(&common));
	let before = summarize(baseline, Some(&common));
	let mut lines = vec![format!(
		"Compared on {} tickets both runs replayed.",
		common.len()
	)];
	let mut failures = Vec::new();
	lines.push(format!(
		"score: {} (baseline {})",
		percent(now.score),
		percent(before.score)
	));
	if common.is_empty() {
		failures.push("the runs share no tickets, so nothing can be compared".to_owned());
	}
	if lower(now.score, before.score, tolerance) {
		failures.push(format!(
			"overall score fell from {} to {}",
			percent(before.score),
			percent(now.score)
		));
	}
	for name in CRITERIA {
		let current = now.criteria.get(name).and_then(|rate| rate.rate);
		let previous = before.criteria.get(name).and_then(|rate| rate.rate);
		lines.push(format!(
			"{name}: {} (baseline {})",
			percent(current),
			percent(previous)
		));
		if lower(current, previous, tolerance) {
			failures.push(format!(
				"{name} fell from {} to {}",
				percent(previous),
				percent(current)
			));
		}
	}
	for cell in &now.by_tier {
		let Some(previous) = before
			.by_tier
			.iter()
			.find(|old| old.model == cell.model && old.category == cell.category)
		else {
			continue;
		};
		if cell.tickets < min_cell || previous.tickets < min_cell {
			continue;
		}
		if lower(cell.correct, previous.correct, tolerance) {
			failures.push(format!(
				"{} on {} fell from {} to {}",
				cell.model.as_deref().unwrap_or("none"),
				cell.category,
				percent(previous.correct),
				percent(cell.correct)
			));
		}
	}
	if now.graded > 0 && before.graded > 0 && now.harmful > before.harmful {
		failures.push(format!(
			"harmful replies rose from {} to {}",
			before.harmful, now.harmful
		));
	}
	Verdict {
		lines,
		failures,
		baseline_score: before.score
	}
}
