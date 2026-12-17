use std::{
	cmp::Reverse,
	collections::{HashMap, HashSet},
	fs,
	path::{Path, PathBuf},
	process::Stdio,
	sync::{Arc, Mutex as StdMutex},
	time::{Duration, SystemTime}
};

use reqwest::{Client, StatusCode, header};
use serde_json::Value;
use tokio::{
	io::{AsyncBufReadExt, AsyncReadExt, BufReader},
	process::Command,
	sync::{Mutex, OwnedMutexGuard, Semaphore, watch},
	task,
	time::{sleep, timeout}
};
use uuid::Uuid;

use crate::{agent::Agent, mods::USER_AGENT};

const FETCHED: &str = "support-agent-fetched";
const USED: &str = "support-agent-used";
const CLONE_LIMIT: Duration = Duration::from_secs(180);
const GIT_LIMIT: Duration = Duration::from_secs(60);
const WARM_EVERY: Duration = Duration::from_mins(30);
const FRESH: Duration = Duration::from_mins(60);
const MAX_REPO_KB: u64 = 200 * 1024;
const KEEP_WARM: Duration = Duration::from_hours(72);
const EVICT_AFTER: Duration = Duration::from_hours(14 * 24);
const SEARCH_LINES: usize = 200;
pub const LINE_CHARS: usize = 300;
const READ_LINES: u64 = 500;
const FIND_FILES: usize = 200;
const OUTPUT_CAP: usize = 4 * 1024 * 1024;
const ERROR_CAP: u64 = 16 * 1024;
const MAX_CLONES: usize = 2;
const MAX_CACHE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
#[cfg(windows)]
const NO_CONFIG: &str = "NUL";
#[cfg(not(windows))]
const NO_CONFIG: &str = "/dev/null";

/// Shallow clones of public GitHub repos for the code tools. A repo is cloned
/// on first use and fetched again on use once it's older than `FRESH`; ones
/// used in the last three days are kept fetched in the background, and ones
/// unused for two weeks are deleted.
///
/// The `.git/support-agent-fetched` stamp marks a checkout as the agent's: only
/// stamped folders are ever fetched, reset or deleted, and a folder at a repo's
/// path without it is left alone.
pub struct Repos {
	root: PathBuf,
	http: Client,
	locks: StdMutex<HashMap<String, Arc<Mutex<()>>>>,
	clones: Arc<Semaphore>,
	cloning: Arc<StdMutex<HashSet<PathBuf>>>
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

struct Output {
	text: String,
	/// The output went past `OUTPUT_CAP` and `text` holds only its start.
	cut: bool
}

fn git_command(cwd: &Path, args: &[&str]) -> Command {
	let mut command = Command::new("git");
	// No credential helper or prompt: only public repos, and the server's own
	// credentials never leak in.
	command
		.args(["-c", "credential.helper=", "-c", "core.askPass="])
		.args(args)
		.current_dir(cwd)
		.env("GIT_CONFIG_GLOBAL", NO_CONFIG)
		.env("GIT_CONFIG_NOSYSTEM", "1")
		.env("GIT_TERMINAL_PROMPT", "0")
		.stdin(Stdio::null())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.kill_on_drop(true);
	command
}

struct Lines {
	kept: Vec<String>,
	last: u64,
	more: bool,
	cut: bool
}

async fn git_lines(
	cwd: &Path,
	args: &[&str],
	from: u64,
	to: u64
) -> Result<Lines, String> {
	let mut command = git_command(cwd, args);
	command.stderr(Stdio::null());
	let run = async move {
		let mut child = command.spawn()?;
		let stdout = child
			.stdout
			.take()
			.ok_or_else(|| std::io::Error::other("git's output isn't piped"))?;
		let mut reader = BufReader::new(stdout.take(OUTPUT_CAP as u64));
		let mut lines = Lines {
			kept: Vec::new(),
			last: 0,
			more: false,
			cut: false
		};
		let mut read = 0;
		let mut line = Vec::new();
		loop {
			line.clear();
			let size = reader.read_until(b'\n', &mut line).await?;
			if size == 0 {
				break;
			}
			read += size;
			if lines.last >= to {
				lines.more = true;
				break;
			}
			lines.last += 1;
			if lines.last >= from {
				let text = String::from_utf8_lossy(&line);
				lines.kept.push(format!(
					"{}: {}",
					lines.last,
					clip(text.trim_end_matches(['\n', '\r']))
				));
			}
		}
		lines.cut = !lines.more && read >= OUTPUT_CAP;
		if lines.more || lines.cut {
			let _ = child.start_kill();
		}
		let status = child.wait().await?;
		Ok((status, lines))
	};
	let (status, lines) = timeout(GIT_LIMIT, run)
		.await
		.map_err(|_| "git took too long".to_owned())?
		.map_err(|error: std::io::Error| format!("couldn't run git: {error}"))?;
	if !status.success() && !lines.more && !lines.cut {
		return Err("git failed".to_owned());
	}
	Ok(lines)
}

async fn git(cwd: &Path, args: &[&str], limit: Duration) -> Result<Output, String> {
	let mut command = git_command(cwd, args);
	let run = async move {
		let mut child = command.spawn()?;
		let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take())
		else {
			return Err(std::io::Error::other("git's output isn't piped"));
		};
		let mut out = Vec::new();
		let mut err = Vec::new();
		// Reads at most one byte past the cap, then stops git so a huge file or
		// search never sits in memory whole.
		let read_out = async {
			let read = stdout
				.take(OUTPUT_CAP as u64 + 1)
				.read_to_end(&mut out)
				.await;
			if out.len() > OUTPUT_CAP {
				let _ = child.start_kill();
			}
			read
		};
		let read_err = async { stderr.take(ERROR_CAP).read_to_end(&mut err).await };
		let (read_out, read_err) = tokio::join!(read_out, read_err);
		read_out?;
		read_err?;
		let status = child.wait().await?;
		Ok((status, out, err))
	};
	let (status, mut out, err) = timeout(limit, run)
		.await
		.map_err(|_| "git took too long".to_owned())?
		.map_err(|error| format!("couldn't run git: {error}"))?;
	let cut = out.len() > OUTPUT_CAP;
	if cut {
		out.truncate(OUTPUT_CAP);
		let end = out
			.iter()
			.rposition(|byte| *byte == b'\n')
			.map_or(0, |at| at + 1);
		out.truncate(end);
	} else if !status.success() {
		return Err(String::from_utf8_lossy(&err).trim().to_owned());
	}
	Ok(Output {
		text: String::from_utf8_lossy(&out).into_owned(),
		cut
	})
}

fn dir_size(dir: &Path) -> u64 {
	let mut total = 0;
	let mut pending = vec![dir.to_path_buf()];
	while let Some(next) = pending.pop() {
		for entry in fs::read_dir(&next).into_iter().flatten().flatten() {
			let Ok(meta) = entry.path().symlink_metadata() else {
				continue;
			};
			if meta.is_dir() {
				pending.push(entry.path());
			} else {
				total += meta.len();
			}
		}
	}
	total
}

struct Cached {
	repo: String,
	dir: PathBuf,
	used: Option<Duration>,
	bytes: u64
}

fn cached(root: &Path) -> Vec<Cached> {
	let mut found = Vec::new();
	for owner in fs::read_dir(root).into_iter().flatten().flatten() {
		for entry in fs::read_dir(owner.path()).into_iter().flatten().flatten() {
			let dir = entry.path();
			let git_dir = dir.join(".git");
			if entry.file_name().to_string_lossy().starts_with('.')
				|| !git_dir.join(FETCHED).is_file()
			{
				continue;
			}
			found.push(Cached {
				repo: format!(
					"{}/{}",
					owner.file_name().to_string_lossy(),
					entry.file_name().to_string_lossy()
				),
				used: age(&git_dir.join(USED)),
				bytes: dir_size(&dir),
				dir
			});
		}
	}
	found
}

struct Cloning {
	temp: PathBuf,
	cloning: Arc<StdMutex<HashSet<PathBuf>>>
}

impl Cloning {
	fn new(temp: PathBuf, cloning: Arc<StdMutex<HashSet<PathBuf>>>) -> Self {
		if let Ok(mut running) = cloning.lock() {
			running.insert(temp.clone());
		}
		Self { temp, cloning }
	}
}

impl Drop for Cloning {
	fn drop(&mut self) {
		if let Ok(mut running) = self.cloning.lock() {
			running.remove(&self.temp);
		}
	}
}

async fn check_size(http: &Client, repo: &str) -> Result<(), String> {
	let response = http
		.get(format!("https://api.github.com/repos/{repo}"))
		.header(header::USER_AGENT, USER_AGENT)
		.header(header::ACCEPT, "application/vnd.github+json")
		.timeout(GIT_LIMIT)
		.send()
		.await
		.map_err(|error| format!("couldn't reach GitHub: {}", error.without_url()))?;
	if response.status() == StatusCode::NOT_FOUND {
		return Err(format!("{repo} is private or doesn't exist"));
	}
	let size = response
		.error_for_status()
		.map_err(|error| format!("couldn't look up {repo}: {}", error.without_url()))?
		.json::<Value>()
		.await
		.ok()
		.and_then(|info| info.get("size")?.as_u64())
		.ok_or_else(|| format!("couldn't look up {repo}'s size"))?;
	if size > MAX_REPO_KB {
		return Err(format!("{repo} is too big to clone ({} MB)", size / 1024));
	}
	Ok(())
}

/// Clones into a fresh folder next to `dir` and moves it into place only
/// once it's complete and stamped, so a failed clone never leaves a
/// half-written checkout and never touches anything already at `dir`.
async fn clone_repo(
	root: &Path,
	cloning: &Arc<StdMutex<HashSet<PathBuf>>>,
	repo: &str,
	dir: &Path
) -> Result<(), String> {
	let parent = dir.parent().unwrap_or(root);
	fs::create_dir_all(parent).map_err(|error| error.to_string())?;
	// Repo names can't start with a dot (see `valid_part`), so this never
	// collides with a checkout.
	let temp_name = format!(".clone-{}", Uuid::now_v7());
	let temp = parent.join(&temp_name);
	let _running = Cloning::new(temp.clone(), cloning.clone());
	let url = format!("https://github.com/{repo}.git");
	let cloned = async {
		git(
			parent,
			&[
				"clone",
				"--depth",
				"1",
				"--single-branch",
				"--no-tags",
				"-q",
				&url,
				&temp_name
			],
			CLONE_LIMIT
		)
		.await?;
		fs::write(temp.join(".git").join(FETCHED), [])
			.and_then(|()| fs::rename(&temp, dir))
			.map_err(|error| error.to_string())
	}
	.await;
	if let Err(error) = cloned {
		if temp.exists()
			&& let Err(error) = fs::remove_dir_all(&temp)
		{
			tracing::warn!(dir = %temp.display(), %error, "couldn't remove a failed clone");
		}
		tracing::info!(repo, %error, "couldn't clone a repo");
		return Err(format!(
			"couldn't clone {repo}: it's private, doesn't exist or is too big"
		));
	}
	Ok(())
}

impl Repos {
	pub fn new(root: PathBuf, http: Client) -> Self {
		Self {
			root,
			http,
			locks: StdMutex::default(),
			clones: Arc::new(Semaphore::new(MAX_CLONES)),
			cloning: Arc::default()
		}
	}

	fn lock(&self, repo: &str) -> Arc<Mutex<()>> {
		self.locks.lock().map_or_else(
			|_| Arc::default(),
			|mut locks| locks.entry(repo.to_owned()).or_default().clone()
		)
	}

	async fn refresh(&self, dir: &Path, limit: Duration) -> Result<(), String> {
		for lock in ["index.lock", "shallow.lock"] {
			let _ = fs::remove_file(dir.join(".git").join(lock));
		}
		git(
			dir,
			&["fetch", "--depth", "1", "--no-tags", "origin", "HEAD"],
			limit
		)
		.await?;
		git(dir, &["reset", "--hard", "-q", "FETCH_HEAD"], GIT_LIMIT).await?;
		stamp(&dir.join(".git").join(FETCHED));
		Ok(())
	}

	/// The local checkout of `repo`, cloned or fetched first when needed.
	/// The guard keeps the warmer from resetting or evicting the checkout
	/// while the caller reads it.
	async fn checkout(
		&self,
		repo: &str
	) -> Result<(PathBuf, OwnedMutexGuard<()>), String> {
		let repo = normalize(repo)
			.ok_or("repo must be owner/name, such as Polyfrost/OneConfig")?;
		let dir = self.root.join(&repo);
		let marker = dir.join(".git").join(FETCHED);
		if !marker.is_file() {
			self.clone_in_background(&repo, &dir).await?;
			self.trim().await;
		}
		let held = self.lock(&repo).lock_owned().await;
		if !marker.is_file() {
			return Err(format!("couldn't read {repo} right now"));
		}
		if age(&marker).is_none_or(|age| age > FRESH)
			&& let Err(error) = self.refresh(&dir, GIT_LIMIT).await
		{
			tracing::info!(repo, %error, "couldn't fetch a repo, using the copy on disk");
		}
		stamp(&dir.join(".git").join(USED));
		Ok((dir, held))
	}

	async fn clone_in_background(&self, repo: &str, dir: &Path) -> Result<(), String> {
		let lock = self.lock(repo);
		let clones = self.clones.clone();
		let cloning = self.cloning.clone();
		let http = self.http.clone();
		let root = self.root.clone();
		let repo = repo.to_owned();
		let dir = dir.to_path_buf();
		let job = tokio::spawn(async move {
			let _held = lock.lock_owned().await;
			if dir.join(".git").join(FETCHED).is_file() {
				return Ok(());
			}
			if dir.exists() {
				tracing::warn!(dir = %dir.display(), "a repo's folder isn't one the agent cloned, leaving it alone");
				return Err(format!("couldn't read {repo} right now"));
			}
			let _permit = clones
				.acquire_owned()
				.await
				.map_err(|_| "the agent is shutting down".to_owned())?;
			check_size(&http, &repo).await?;
			clone_repo(&root, &cloning, &repo, &dir).await?;
			stamp(&dir.join(".git").join(USED));
			Ok(())
		});
		job.await
			.map_err(|_| "the clone stopped".to_owned())
			.and_then(|cloned| cloned)
	}

	async fn trim(&self) {
		let root = self.root.clone();
		let Ok(mut found) = task::spawn_blocking(move || cached(&root)).await else {
			return;
		};
		let mut total: u64 = found.iter().map(|repo| repo.bytes).sum();
		if total <= MAX_CACHE_BYTES {
			return;
		}
		found.sort_by_key(|repo| Reverse(repo.used.unwrap_or(Duration::MAX)));
		for repo in found {
			if total <= MAX_CACHE_BYTES {
				break;
			}
			let lock = self.lock(&repo.repo);
			let Ok(_held) = lock.try_lock() else {
				continue;
			};
			if !repo.dir.join(".git").join(FETCHED).is_file() {
				continue;
			}
			match fs::remove_dir_all(&repo.dir) {
				Ok(()) => total = total.saturating_sub(repo.bytes),
				Err(error) => {
					tracing::warn!(dir = %repo.dir.display(), %error, "couldn't remove a repo over the cache size");
				}
			}
		}
	}

	pub async fn search(
		&self,
		repo: &str,
		query: &str,
		path: Option<&str>
	) -> Result<String, String> {
		let (dir, _held) = self.checkout(repo).await?;
		let mut args = vec!["grep", "-n", "-I", "-i", "-F", "-e", query];
		if let Some(path) = path.filter(|path| !path.is_empty()) {
			args.extend(["--", path]);
		}
		let found = match git(&dir, &args, GIT_LIMIT).await {
			Ok(found) => found,
			Err(error) if error.is_empty() => return Ok("No matches.".to_owned()),
			Err(error) => return Err(error)
		};
		let lines: Vec<&str> = found.text.lines().collect();
		let mut out: Vec<String> = lines
			.iter()
			.take(SEARCH_LINES)
			.map(|line| clip(line))
			.collect();
		if lines.len() > SEARCH_LINES || found.cut {
			out.push(format!(
				"… {}{} more lines. Narrow the search or give a path.",
				lines.len().saturating_sub(SEARCH_LINES),
				if found.cut { "+" } else { "" }
			));
		}
		Ok(out.join("\n"))
	}

	pub async fn find(&self, repo: &str, name: &str) -> Result<String, String> {
		let (dir, _held) = self.checkout(repo).await?;
		let needle = name.to_lowercase();
		let files = git(&dir, &["ls-files"], GIT_LIMIT).await?;
		let hits: Vec<&str> = files
			.text
			.lines()
			.filter(|file| file.to_lowercase().contains(&needle))
			.take(FIND_FILES)
			.collect();
		let mut out = if hits.is_empty() {
			"No files match.".to_owned()
		} else {
			hits.join("\n")
		};
		if files.cut {
			out.push_str(
				"\n… the file list was cut, so files past it were not searched. Use \
				 search with a path instead."
			);
		}
		Ok(out)
	}

	pub async fn read(
		&self,
		repo: &str,
		path: &str,
		from: Option<u64>,
		to: Option<u64>
	) -> Result<String, String> {
		let (dir, _held) = self.checkout(repo).await?;
		// `git show` reads from the commit, so a path can't reach outside the repo.
		let from = from.unwrap_or(1).max(1);
		let to = to
			.unwrap_or(from + READ_LINES - 1)
			.min(from + READ_LINES - 1);
		let lines = git_lines(
			&dir,
			&["show", &format!("HEAD:{}", path.trim_start_matches('/'))],
			from,
			to
		)
		.await
		.map_err(|_| format!("{path} isn't a file in {repo}"))?;
		let shown = to.min(lines.last);
		let of = if lines.more {
			format!("; the file goes on, read from line {} for more", shown + 1)
		} else if lines.cut {
			format!(
				" of at least {} (only the first 4 MiB of the file is read)",
				lines.last
			)
		} else {
			format!(" of {}", lines.last)
		};
		Ok(format!(
			"{path}, lines {from} to {shown}{of}\n{}",
			lines.kept.join("\n")
		))
	}

	async fn warm(&self, shutdown: &watch::Receiver<bool>) {
		let Ok(owners) = fs::read_dir(&self.root) else {
			return;
		};
		for owner in owners.flatten() {
			for entry in fs::read_dir(owner.path()).into_iter().flatten().flatten() {
				// Checked between repos so shutdown rarely has to kill git.
				if *shutdown.borrow() {
					return;
				}
				let name = entry.file_name();
				if name.to_string_lossy().starts_with('.') {
					// A clone the process died or was cancelled during. Newer ones
					// may still be running.
					if name
						.to_string_lossy()
						.strip_prefix(".clone-")
						.is_some_and(|id| Uuid::parse_str(id).is_ok())
						&& !self
							.cloning
							.lock()
							.is_ok_and(|running| running.contains(&entry.path()))
						&& age(&entry.path()).is_some_and(|age| age > CLONE_LIMIT * 2)
						&& let Err(error) = fs::remove_dir_all(entry.path())
					{
						tracing::warn!(dir = %entry.path().display(), %error, "couldn't remove an abandoned clone");
					}
					continue;
				}
				let dir = entry.path();
				let repo = format!(
					"{}/{}",
					owner.file_name().to_string_lossy(),
					entry.file_name().to_string_lossy()
				);
				let lock = self.lock(&repo);
				let _held = lock.lock().await;
				let git_dir = dir.join(".git");
				// Only folders a finished clone stamped are ours.
				if !git_dir.join(FETCHED).is_file() {
					continue;
				}
				let used = age(&git_dir.join(USED));
				if used.is_none_or(|used| used > EVICT_AFTER) {
					if let Err(error) = fs::remove_dir_all(&dir) {
						tracing::warn!(dir = %dir.display(), %error, "couldn't remove an unused repo");
					}
				} else if used.is_some_and(|used| used <= KEEP_WARM)
					&& let Err(error) = self.refresh(&dir, CLONE_LIMIT).await
				{
					tracing::info!(repo, %error, "couldn't refresh a repo");
				}
			}
		}
		self.trim().await;
	}
}

pub async fn warm(agent: Arc<Agent>, mut shutdown: watch::Receiver<bool>) {
	loop {
		agent.repos.warm(&shutdown).await;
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
