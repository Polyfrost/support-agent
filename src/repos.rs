use std::{
	collections::HashMap,
	fs,
	path::{Path, PathBuf},
	process::Stdio,
	sync::{Arc, Mutex as StdMutex},
	time::{Duration, SystemTime}
};

use tokio::{
	process::Command,
	sync::{Mutex, watch},
	time::{sleep, timeout}
};

use crate::agent::Agent;

const FETCHED: &str = "support-agent-fetched";
const USED: &str = "support-agent-used";
const CLONE_LIMIT: Duration = Duration::from_secs(180);
const GIT_LIMIT: Duration = Duration::from_secs(60);
const WARM_EVERY: Duration = Duration::from_mins(30);
const KEEP_WARM: Duration = Duration::from_hours(72);
const EVICT_AFTER: Duration = Duration::from_hours(14 * 24);
const SEARCH_LINES: usize = 200;
const LINE_CHARS: usize = 300;
const READ_LINES: u64 = 500;
const FIND_FILES: usize = 200;

/// Shallow clones of public GitHub repos for the code tools. A repo is cloned
/// on first use and fetched again on use once it's older than `fresh`; ones
/// used in the last three days are kept fetched in the background, and ones
/// unused for two weeks are deleted.
pub struct Repos {
	root: PathBuf,
	fresh: Duration,
	locks: StdMutex<HashMap<String, Arc<Mutex<()>>>>
}

fn valid_part(part: &str) -> bool {
	!part.is_empty()
		&& part.len() <= 100
		&& !part.starts_with(['.', '-'])
		&& part.chars().all(|character| {
			character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
		})
}

/// `owner/name`, lowercased so one repo gets one folder whatever case the model
/// writes.
pub fn normalize(repo: &str) -> Option<String> {
	let repo = repo
		.trim()
		.trim_start_matches("https://github.com/")
		.trim_end_matches(".git");
	let (owner, name) = repo.split_once('/')?;
	(valid_part(owner) && valid_part(name))
		.then(|| format!("{owner}/{name}").to_lowercase())
}

pub fn age(path: &Path) -> Option<Duration> {
	fs::metadata(path)
		.and_then(|meta| meta.modified())
		.ok()
		.and_then(|at| SystemTime::now().duration_since(at).ok())
}

fn stamp(path: &Path) {
	if let Err(error) = fs::write(path, []) {
		tracing::warn!(path = %path.display(), %error, "couldn't stamp a repo");
	}
}

pub fn clip(line: &str) -> String {
	if line.chars().count() > LINE_CHARS {
		format!("{}…", line.chars().take(LINE_CHARS).collect::<String>())
	} else {
		line.to_owned()
	}
}

async fn git(cwd: &Path, args: &[&str], limit: Duration) -> Result<String, String> {
	let mut command = Command::new("git");
	// No credential helper or prompt: only public repos, and the server's own
	// credentials never leak in.
	command
		.args(["-c", "credential.helper=", "-c", "core.askPass="])
		.args(args)
		.current_dir(cwd)
		.env("GIT_TERMINAL_PROMPT", "0")
		.stdin(Stdio::null())
		.kill_on_drop(true);
	let output = timeout(limit, command.output())
		.await
		.map_err(|_| "git took too long".to_owned())?
		.map_err(|error| format!("couldn't run git: {error}"))?;
	if output.status.success() {
		Ok(String::from_utf8_lossy(&output.stdout).into_owned())
	} else {
		Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
	}
}

impl Repos {
	pub fn new(root: PathBuf, fresh: Duration) -> Self {
		Self {
			root,
			fresh,
			locks: StdMutex::default()
		}
	}

	fn lock(&self, repo: &str) -> Arc<Mutex<()>> {
		self.locks.lock().map_or_else(
			|_| Arc::default(),
			|mut locks| locks.entry(repo.to_owned()).or_default().clone()
		)
	}

	async fn refresh(&self, dir: &Path) -> Result<(), String> {
		git(
			dir,
			&["fetch", "--depth", "1", "--no-tags", "origin", "HEAD"],
			CLONE_LIMIT
		)
		.await?;
		git(dir, &["reset", "--hard", "-q", "FETCH_HEAD"], GIT_LIMIT).await?;
		stamp(&dir.join(".git").join(FETCHED));
		Ok(())
	}

	/// The local checkout of `repo`, cloned or fetched first when needed.
	async fn checkout(&self, repo: &str) -> Result<PathBuf, String> {
		let repo = normalize(repo)
			.ok_or("repo must be owner/name, such as Polyfrost/OneConfig")?;
		let lock = self.lock(&repo);
		let _held = lock.lock().await;
		let dir = self.root.join(&repo);
		let marker = dir.join(".git").join(FETCHED);
		if !dir.join(".git").is_dir() {
			let parent = dir.parent().unwrap_or(&self.root);
			fs::create_dir_all(parent).map_err(|error| error.to_string())?;
			let url = format!("https://github.com/{repo}.git");
			// git runs in `parent`, so the target is the bare folder name.
			let target = repo.rsplit('/').next().unwrap_or(&repo);
			if let Err(error) = git(
				parent,
				&[
					"clone",
					"--depth",
					"1",
					"--single-branch",
					"--no-tags",
					"-q",
					&url,
					target
				],
				CLONE_LIMIT
			)
			.await
			{
				let _ = fs::remove_dir_all(&dir);
				tracing::info!(repo, %error, "couldn't clone a repo");
				return Err(format!(
					"couldn't clone {repo}: it's private, doesn't exist or is too big"
				));
			}
			stamp(&marker);
		} else if age(&marker).is_none_or(|age| age > self.fresh)
			&& let Err(error) = self.refresh(&dir).await
		{
			tracing::info!(repo, %error, "couldn't fetch a repo, using the copy on disk");
		}
		stamp(&dir.join(".git").join(USED));
		Ok(dir)
	}

	pub async fn search(
		&self,
		repo: &str,
		query: &str,
		path: Option<&str>
	) -> Result<String, String> {
		let dir = self.checkout(repo).await?;
		let mut args = vec![
			"grep",
			"-n",
			"-I",
			"-i",
			"-F",
			"--max-count",
			"20",
			"-e",
			query,
		];
		if let Some(path) = path.filter(|path| !path.is_empty()) {
			args.extend(["--", path]);
		}
		let found = match git(&dir, &args, GIT_LIMIT).await {
			Ok(found) => found,
			Err(error) if error.is_empty() => return Ok("No matches.".to_owned()),
			Err(error) => return Err(error)
		};
		let lines: Vec<&str> = found.lines().collect();
		let mut out: Vec<String> = lines
			.iter()
			.take(SEARCH_LINES)
			.map(|line| clip(line))
			.collect();
		if lines.len() > SEARCH_LINES {
			out.push(format!(
				"… {} more lines. Narrow the search or give a path.",
				lines.len() - SEARCH_LINES
			));
		}
		Ok(out.join("\n"))
	}

	pub async fn find(&self, repo: &str, name: &str) -> Result<String, String> {
		let dir = self.checkout(repo).await?;
		let needle = name.to_lowercase();
		let files = git(&dir, &["ls-files"], GIT_LIMIT).await?;
		let hits: Vec<&str> = files
			.lines()
			.filter(|file| file.to_lowercase().contains(&needle))
			.take(FIND_FILES)
			.collect();
		Ok(if hits.is_empty() {
			"No files match.".to_owned()
		} else {
			hits.join("\n")
		})
	}

	pub async fn read(
		&self,
		repo: &str,
		path: &str,
		from: Option<u64>,
		to: Option<u64>
	) -> Result<String, String> {
		let dir = self.checkout(repo).await?;
		// `git show` reads from the commit, so a path can't reach outside the repo.
		let text = git(
			&dir,
			&["show", &format!("HEAD:{}", path.trim_start_matches('/'))],
			GIT_LIMIT
		)
		.await
		.map_err(|_| format!("{path} isn't a file in {repo}"))?;
		let total = text.lines().count() as u64;
		let from = from.unwrap_or(1).max(1);
		let to = to
			.unwrap_or(from + READ_LINES - 1)
			.min(from + READ_LINES - 1)
			.min(total);
		let usize_of = |value: u64| usize::try_from(value).unwrap_or(usize::MAX);
		let body: Vec<String> = text
			.lines()
			.enumerate()
			.skip(usize_of(from - 1))
			.take(usize_of(to.saturating_sub(from) + 1))
			.map(|(at, line)| format!("{}: {}", at + 1, clip(line)))
			.collect();
		Ok(format!(
			"{path}, lines {from} to {to} of {total}\n{}",
			body.join("\n")
		))
	}

	async fn warm(&self) {
		let Ok(owners) = fs::read_dir(&self.root) else {
			return;
		};
		for owner in owners.flatten() {
			for entry in fs::read_dir(owner.path()).into_iter().flatten().flatten() {
				let dir = entry.path();
				let repo = format!(
					"{}/{}",
					owner.file_name().to_string_lossy(),
					entry.file_name().to_string_lossy()
				);
				let lock = self.lock(&repo);
				let _held = lock.lock().await;
				let git_dir = dir.join(".git");
				// Only folders a finished clone stamped are ours: anything else
				// is someone else's data or a clone still running.
				if !git_dir.join(FETCHED).is_file() {
					continue;
				}
				let used = age(&git_dir.join(USED));
				if used.is_none_or(|used| used > EVICT_AFTER) {
					if let Err(error) = fs::remove_dir_all(&dir) {
						tracing::warn!(dir = %dir.display(), %error, "couldn't remove an unused repo");
					}
				} else if used.is_some_and(|used| used <= KEEP_WARM)
					&& let Err(error) = self.refresh(&dir).await
				{
					tracing::info!(repo, %error, "couldn't refresh a repo");
				}
			}
		}
	}
}

pub async fn warm(agent: Arc<Agent>, mut shutdown: watch::Receiver<bool>) {
	loop {
		agent.repos.warm().await;
		tokio::select! {
			() = sleep(WARM_EVERY) => {}
			_ = shutdown.changed() => return
		}
	}
}

#[cfg(test)]
mod tests {
	use super::normalize;

	#[test]
	fn repo_names_are_checked() {
		assert_eq!(
			normalize("Polyfrost/OneConfig").as_deref(),
			Some("polyfrost/oneconfig")
		);
		assert_eq!(
			normalize("https://github.com/CaffeineMC/sodium.git").as_deref(),
			Some("caffeinemc/sodium")
		);
		assert!(normalize("../etc").is_none());
		assert!(normalize("a/-rf").is_none());
		assert!(normalize("a/b/c").is_none());
		assert!(normalize("a b/c").is_none());
	}
}
