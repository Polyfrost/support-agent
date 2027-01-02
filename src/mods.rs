#![expect(
	clippy::case_sensitive_file_extension_comparisons,
	reason = "jar entry names are case-sensitive"
)]

use std::{
	borrow::Cow,
	cmp::Reverse,
	collections::{BTreeMap, HashMap},
	fmt::Write,
	fs::{self, File},
	hash::{DefaultHasher, Hash, Hasher},
	io::Read,
	path::{Path, PathBuf, absolute},
	process::Stdio,
	time::{Duration, SystemTime},
};

use reqwest::{Client, Response, StatusCode, header};
use serde_json::Value;
use tokio::{process::Command, task, time::timeout};
use uuid::Uuid;
use zip::ZipArchive;

use crate::repos::{LINE_CHARS, age, clip, normalize};

pub const USER_AGENT: &str = "Polyfrost-support-agent";
const MAX_SEARCH: usize = 80;
const MODRINTH: &str = "https://api.modrinth.com/v2";
const MAX_JAR: usize = 60 * 1024 * 1024;
const DOWNLOAD_LIMIT: Duration = Duration::from_secs(120);
const API_LIMIT: Duration = Duration::from_secs(20);
const DECOMPILE_LIMIT: Duration = Duration::from_secs(60);
const EVICT_AFTER: Duration = Duration::from_hours(14 * 24);
const OWNED: &str = ".support-agent-mods";
const MAX_ENTRY: u64 = 4 * 1024 * 1024;
const MAX_READ: u64 = 24 * 1024 * 1024;
const MAX_INNER: usize = 300;
const READ_LINES: usize = 500;
const DECOMPILED_LINES: usize = 600;
const METADATA_LINES: usize = 60;
const METADATA_LINE_CHARS: usize = 1500;
const LIST_NAMES: usize = 60;
const METADATA: [&str; 5] = [
	"fabric.mod.json",
	"quilt.mod.json",
	"META-INF/neoforge.mods.toml",
	"META-INF/mods.toml",
	"mcmod.info",
];
const SOURCE_LINKS: [&str; 2] =
	["/contact/sources", "/quilt_loader/metadata/contact/sources"];
const OTHER_LINKS: [&str; 6] = [
	"/contact/issues",
	"/contact/homepage",
	"/quilt_loader/metadata/contact/issues",
	"/quilt_loader/metadata/contact/homepage",
	"/0/url",
	"/modList/0/url",
];

pub async fn read_capped(mut response: Response, cap: usize) -> Result<Vec<u8>, String> {
	if response
		.content_length()
		.is_some_and(|length| length > cap as u64)
	{
		return Err(format!("the file is over {} MB", cap / 1024 / 1024));
	}
	let mut body = Vec::new();
	while let Some(chunk) = response
		.chunk()
		.await
		.map_err(|error| format!("the download failed: {}", error.without_url()))?
	{
		if body.len() + chunk.len() > cap {
			return Err(format!("the file is over {} MB", cap / 1024 / 1024));
		}
		body.extend_from_slice(&chunk);
	}
	Ok(body)
}

pub struct Source<'a> {
	pub project: &'a str,
	pub mc_version: Option<&'a str>,
	pub loader: Option<&'a str>,
	pub version: Option<&'a str>,
}

pub struct Mods {
	http: Client,
	root: PathBuf,
	decompiler: Option<PathBuf>,
}

fn allowed_url(url: &str) -> bool {
	let Some(rest) = url.strip_prefix("https://") else {
		return false;
	};
	let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
	let parts: Vec<&str> = path.split('/').collect();
	match host {
		"cdn.modrinth.com" => parts.first() == Some(&"data"),
		"github.com" => {
			parts.len() >= 6 && parts[2] == "releases" && parts[3] == "download"
		}
		_ => false,
	}
}

fn valid_project(project: &str) -> bool {
	!project.is_empty()
		&& project.len() <= 64
		&& project
			.chars()
			.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn facets(mc_version: &str, loader: &str) -> String {
	let mut facets = Vec::new();
	if !mc_version.trim().is_empty() {
		facets.push([format!("versions:{}", mc_version.trim())]);
	}
	if !loader.trim().is_empty() {
		facets.push([format!("categories:{}", loader.trim().to_lowercase())]);
	}
	serde_json::json!(facets).to_string()
}

fn search_results(found: &Value) -> String {
	let hits = found.get("hits").and_then(Value::as_array);
	let rows: Vec<String> = hits
		.into_iter()
		.flatten()
		.map(|hit| {
			let text =
				|key: &str| hit.get(key).and_then(Value::as_str).unwrap_or_default();
			let categories = hit
				.get("categories")
				.and_then(Value::as_array)
				.into_iter()
				.flatten()
				.filter_map(Value::as_str)
				.collect::<Vec<_>>()
				.join(", ");
			format!(
				"{} | {} by {} | {} | {} downloads | {categories} | {}",
				text("slug"),
				text("title"),
				text("author"),
				text("project_type"),
				hit.get("downloads").and_then(Value::as_u64).unwrap_or(0),
				text("description")
			)
		})
		.collect();
	if rows.is_empty() {
		return "Nothing on Modrinth has every one of those words for that version and \
		        loader. Search again with just the name or one key word, and without \
		        mc_version and loader. A mod can also be on CurseForge or GitHub only."
			.to_owned();
	}
	format!(
		"slug | title and author | type | downloads | categories | description\n{}",
		rows.join("\n")
	)
}

fn cache_name(url: &str) -> String {
	let mut hasher = DefaultHasher::new();
	url.hash(&mut hasher);
	let tail: String = url
		.rsplit('/')
		.next()
		.unwrap_or_default()
		.chars()
		.filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
		.take(60)
		.collect();
	format!("{:016x}-{}", hasher.finish(), tail.trim_end_matches(".jar"))
}

fn cache_file(name: &str) -> bool {
	if let Some(id) = name.strip_suffix(".part") {
		return Uuid::parse_str(id).is_ok();
	}
	name.ends_with(".jar")
		&& name.as_bytes().get(16) == Some(&b'-')
		&& name.get(..16).is_some_and(|hash| {
			hash.bytes()
				.all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
		})
}

fn class_path(class: &str) -> Option<String> {
	let class = class
		.trim()
		.trim_end_matches(".class")
		.trim_end_matches(".java")
		.replace('.', "/");
	(!class.is_empty()
		&& !class.starts_with('/')
		&& !class.contains("//")
		&& class
			.chars()
			.all(|c| c.is_alphanumeric() || matches!(c, '/' | '_' | '$' | '-')))
	.then_some(class)
}

fn text_of(
	archive: &mut ZipArchive<File>,
	name: &str,
	budget: &mut u64,
) -> Option<String> {
	let entry = archive.by_name(name).ok()?;
	if entry.is_dir() || entry.size() > MAX_ENTRY || entry.size() > *budget {
		return None;
	}
	let mut bytes = Vec::new();
	entry
		.take(MAX_ENTRY.min(*budget))
		.read_to_end(&mut bytes)
		.ok()?;
	*budget = budget.saturating_sub(bytes.len() as u64);
	(!bytes.contains(&0)).then(|| String::from_utf8_lossy(&bytes).into_owned())
}

fn names(list: Option<&Value>) -> Vec<String> {
	list.and_then(Value::as_array)
		.into_iter()
		.flatten()
		.filter_map(|item| {
			item.as_str()
				.or_else(|| item.get("config").and_then(Value::as_str))
				.or_else(|| item.get("value").and_then(Value::as_str))
				.map(str::to_owned)
		})
		.collect()
}

fn capped(names: &[String]) -> String {
	let mut out = names
		.iter()
		.take(LIST_NAMES)
		.cloned()
		.collect::<Vec<_>>()
		.join(", ");
	if names.len() > LIST_NAMES {
		let _ = write!(out, ", … {} more", names.len() - LIST_NAMES);
	}
	out
}

fn github_repo(link: &str) -> Option<String> {
	let link = link.trim();
	let link = link
		.strip_prefix("https://")
		.or_else(|| link.strip_prefix("http://"))?;
	let path = link
		.strip_prefix("www.")
		.unwrap_or(link)
		.strip_prefix("github.com/")?;
	let mut parts = path.split(['/', '?', '#']);
	normalize(&format!("{}/{}", parts.next()?, parts.next()?))
}

enum Repo {
	Source(String),
	/// Closed mods often have a public repo for issues only.
	Linked(String),
}

fn repo_in(metadata: &str) -> Option<Repo> {
	if let Ok(json) = serde_json::from_str::<Value>(metadata) {
		let first = |keys: &[&str]| {
			keys.iter()
				.filter_map(|key| json.pointer(key).and_then(Value::as_str))
				.find_map(github_repo)
		};
		return first(&SOURCE_LINKS)
			.map(Repo::Source)
			.or_else(|| first(&OTHER_LINKS).map(Repo::Linked));
	}
	metadata
		.lines()
		.filter_map(|line| line.split_once('='))
		.filter(|(key, _)| matches!(key.trim(), "issueTrackerURL" | "displayURL"))
		.find_map(|(_, value)| github_repo(value.split(['"', '\'']).nth(1)?))
		.map(Repo::Linked)
}

fn jar_repo(jar: &Path) -> Option<Repo> {
	let (mut archive, _) = open(jar).ok()?;
	let mut budget = MAX_READ;
	METADATA
		.iter()
		.filter_map(|name| text_of(&mut archive, name, &mut budget))
		.find_map(|text| repo_in(&text))
}

fn open(jar: &Path) -> Result<(ZipArchive<File>, Vec<String>), String> {
	let archive = ZipArchive::new(File::open(jar).map_err(|error| error.to_string())?)
		.map_err(|_| "the download isn't a valid jar".to_owned())?;
	let entries = archive
		.file_names()
		.filter_map(|name| name.ok().map(Cow::into_owned))
		.collect();
	Ok((archive, entries))
}

fn inspect(jar: &Path) -> Result<String, String> {
	let (mut archive, entries) = open(jar)?;
	let mut budget = MAX_READ;
	let mut out = String::new();
	let classes: Vec<&String> = entries
		.iter()
		.filter(|name| name.ends_with(".class"))
		.collect();
	let mut packages: BTreeMap<&str, usize> = BTreeMap::new();
	for class in &classes {
		*packages
			.entry(
				class
					.rsplit_once('/')
					.map_or("(default)", |(package, _)| package),
			)
			.or_default() += 1;
	}
	let _ = writeln!(
		out,
		"{} files, {} classes in {} packages",
		entries.len(),
		classes.len(),
		packages.len()
	);

	let mut entrypoints = Vec::new();
	for name in METADATA {
		let Some(text) = text_of(&mut archive, name, &mut budget) else {
			continue;
		};
		let json = serde_json::from_str::<Value>(&text).ok();
		let shown = match json.as_ref().and_then(Value::as_object) {
			Some(fields) => {
				let first = ["id", "version", "name", "schemaVersion"];
				let skipped = [
					"authors",
					"contributors",
					"contact",
					"icon",
					"custom",
					"description",
					"jars",
					"entrypoints",
				];
				first
					.iter()
					.filter_map(|key| fields.get_key_value(*key))
					.chain(fields.iter().filter(|(key, _)| {
						!first.contains(&key.as_str()) && !skipped.contains(&key.as_str())
					}))
					.map(|(key, value)| format!("{key}: {value}"))
					.collect::<Vec<_>>()
					.join("\n")
			}
			None => text.clone(),
		};
		let lines: Vec<String> = shown
			.lines()
			.take(METADATA_LINES)
			.map(|line| line.chars().take(METADATA_LINE_CHARS).collect())
			.collect();
		let _ = writeln!(out, "\n{name}:\n{}", lines.join("\n"));
		if shown.lines().count() > METADATA_LINES {
			let _ = writeln!(
				out,
				"… {} more lines, read_mod_file has the rest",
				shown.lines().count() - METADATA_LINES
			);
		}
		if let Some(json) = json {
			let points = json
				.get("entrypoints")
				.or_else(|| json.pointer("/quilt_loader/entrypoints"));
			for (kind, list) in points.and_then(Value::as_object).into_iter().flatten() {
				let list = if list.is_array() {
					names(Some(list))
				} else {
					list.as_str().map(str::to_owned).into_iter().collect()
				};
				entrypoints.push(format!("{kind}: {}", list.join(", ")));
			}
		}
	}
	if !entrypoints.is_empty() {
		let _ = writeln!(out, "\nentrypoints:\n  {}", entrypoints.join("\n  "));
	}
	if let Some(manifest) = text_of(&mut archive, "META-INF/MANIFEST.MF", &mut budget) {
		let useful: Vec<&str> = manifest
			.lines()
			.filter(|line| {
				[
					"MixinConfigs",
					"FMLCorePlugin",
					"TweakClass",
					"Automatic-Module-Name",
					"Implementation-Version",
					"FMLAT",
				]
				.iter()
				.any(|key| line.starts_with(key))
			})
			.collect();
		if !useful.is_empty() {
			let _ = writeln!(out, "\nmanifest:\n  {}", useful.join("\n  "));
		}
	}

	let configs: Vec<&String> = entries
		.iter()
		.filter(|name| {
			let file = name.rsplit('/').next().unwrap_or(name).to_lowercase();
			file.ends_with(".json") && file.contains("mixin") && !file.contains("refmap")
		})
		.collect();
	for config in configs.iter().take(20) {
		let Some(json) = text_of(&mut archive, config, &mut budget)
			.and_then(|text| serde_json::from_str::<Value>(&text).ok())
		else {
			continue;
		};
		let field = |key: &str| {
			json.get(key)
				.map(|value| value.to_string().trim_matches('"').to_owned())
		};
		let mut line = format!("\nmixin config {config}:");
		for key in ["package", "plugin", "priority", "required", "minVersion"] {
			if let Some(value) = field(key) {
				let _ = write!(line, " {key} {value},");
			}
		}
		out.push_str(line.trim_end_matches(','));
		out.push('\n');
		for side in ["mixins", "client", "server"] {
			let list = names(json.get(side));
			if !list.is_empty() {
				let _ = writeln!(out, "  {side}: {}", capped(&list));
			}
		}
	}

	let bundled: Vec<String> = entries
		.iter()
		.filter(|name| {
			name.ends_with(".jar")
				&& (name.starts_with("META-INF/jars/")
					|| name.starts_with("META-INF/jarjar/"))
		})
		.map(|name| name.rsplit('/').next().unwrap_or(name).to_owned())
		.collect();
	if !bundled.is_empty() {
		let _ = writeln!(out, "\nbundled jars (jar-in-jar): {}", capped(&bundled));
	}
	let mut biggest: Vec<(&str, usize)> = packages.into_iter().collect();
	biggest.sort_by_key(|(_, count)| Reverse(*count));
	let rows: Vec<String> = biggest
		.iter()
		.take(15)
		.map(|(package, count)| format!("{package} {count}"))
		.collect();
	let _ = writeln!(out, "\nbiggest packages (classes): {}", rows.join(", "));
	Ok(out)
}

fn read_file(jar: &Path, path: &str, from: usize) -> Result<String, String> {
	let (mut archive, entries) = open(jar)?;
	let path = path.trim().trim_start_matches('/');
	let mut budget = MAX_ENTRY;
	let Some(text) = text_of(&mut archive, path, &mut budget) else {
		if path.ends_with(".class") {
			return Err("That's a class file. Use decompile_class.".to_owned());
		}
		let needle = path.rsplit('/').next().unwrap_or(path).to_lowercase();
		let similar: Vec<&str> = entries
			.iter()
			.filter(|name| !needle.is_empty() && name.to_lowercase().contains(&needle))
			.take(20)
			.map(String::as_str)
			.collect();
		return Err(if similar.is_empty() {
			format!("{path} isn't a text file in the jar")
		} else {
			format!(
				"{path} isn't a text file in the jar. Similar: {}",
				similar.join(", ")
			)
		});
	};
	let text = if path.ends_with(".json")
		&& text.lines().any(|line| line.chars().count() > LINE_CHARS)
	{
		serde_json::from_str::<Value>(&text)
			.ok()
			.and_then(|json| serde_json::to_string_pretty(&json).ok())
			.unwrap_or(text)
	} else {
		text
	};
	let total = text.lines().count();
	let from = from.max(1);
	let body: Vec<String> = text
		.lines()
		.enumerate()
		.skip(from - 1)
		.take(READ_LINES)
		.map(|(at, line)| format!("{}: {}", at + 1, clip(line)))
		.collect();
	let to = (from + body.len()).saturating_sub(1);
	Ok(format!(
		"{path}, lines {from} to {to} of {total}\n{}",
		body.join("\n")
	))
}

fn class_files(jar: &Path, class: &str) -> Result<Vec<(String, Vec<u8>)>, String> {
	let (mut archive, entries) = open(jar)?;
	let outer = format!("{class}.class");
	let inner = format!("{class}$");
	let wanted: Vec<&String> = entries
		.iter()
		.filter(|name| {
			**name == outer
				|| (name.starts_with(&inner)
					&& name.ends_with(".class")
					&& !name[inner.len()..].contains('/'))
		})
		.take(MAX_INNER)
		.collect();
	if !wanted.contains(&&outer) {
		let simple = class.rsplit('/').next().unwrap_or(class);
		let similar: Vec<&str> = entries
			.iter()
			.filter(|name| name.ends_with(&format!("/{simple}.class")))
			.take(10)
			.map(String::as_str)
			.collect();
		return Err(if similar.is_empty() {
			format!("{} isn't in the jar", class.replace('/', "."))
		} else {
			format!(
				"{} isn't in the jar. Did you mean: {}",
				class.replace('/', "."),
				similar.join(", ")
			)
		});
	}
	let mut budget = MAX_READ;
	let mut files = Vec::new();
	for name in wanted {
		let entry = archive.by_name(name).map_err(|error| error.to_string())?;
		if entry.size() > MAX_ENTRY || entry.size() > budget {
			return Err("the class is too big to read".to_owned());
		}
		let mut bytes = Vec::new();
		entry
			.take(MAX_ENTRY)
			.read_to_end(&mut bytes)
			.map_err(|_| "the jar is damaged".to_owned())?;
		budget = budget.saturating_sub(bytes.len() as u64);
		let file = name.rsplit('/').next().unwrap_or(name).to_owned();
		if file
			.chars()
			.all(|c| c.is_alphanumeric() || matches!(c, '_' | '$' | '-' | '.'))
			&& !file.starts_with('.')
		{
			files.push((file, bytes));
		}
	}
	Ok(files)
}

struct Reader<'a> {
	data: &'a [u8],
	at: usize,
}

impl Reader<'_> {
	fn bytes(&mut self, len: usize) -> Option<&[u8]> {
		let slice = self.data.get(self.at..self.at.checked_add(len)?)?;
		self.at += len;
		Some(slice)
	}

	fn u16(&mut self) -> Option<u16> {
		self.bytes(2)
			.map(|bytes| u16::from_be_bytes([bytes[0], bytes[1]]))
	}

	fn u32(&mut self) -> Option<u32> {
		self.bytes(4)
			.map(|bytes| u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
	}
}

fn access(flags: u16, method: bool) -> String {
	let mut words = Vec::new();
	for (bit, word) in [
		(0x1, "public"),
		(0x2, "private"),
		(0x4, "protected"),
		(0x8, "static"),
		(0x10, "final"),
	] {
		if flags & bit != 0 {
			words.push(word);
		}
	}
	if method && flags & 0x20 != 0 {
		words.push("synchronized");
	}
	if method && flags & 0x400 != 0 {
		words.push("abstract");
	}
	if flags & 0x1000 != 0 {
		words.push("synthetic");
	}
	words.join(" ")
}

fn signatures(class: &[u8]) -> Option<String> {
	let mut reader = Reader { data: class, at: 0 };
	if reader.u32()? != 0xCAFE_BABE {
		return None;
	}
	reader.bytes(4)?;
	let count = reader.u16()?;
	let mut utf8: HashMap<u16, String> = HashMap::new();
	let mut classes: HashMap<u16, u16> = HashMap::new();
	let mut index = 1;
	while index < count {
		let tag = reader.bytes(1)?[0];
		match tag {
			1 => {
				let len = reader.u16()?;
				utf8.insert(
					index,
					String::from_utf8_lossy(reader.bytes(usize::from(len))?).into_owned(),
				);
			}
			7 => {
				classes.insert(index, reader.u16()?);
			}
			8 | 16 | 19 | 20 => {
				reader.bytes(2)?;
			}
			15 => {
				reader.bytes(3)?;
			}
			3 | 4 | 9 | 10 | 11 | 12 | 17 | 18 => {
				reader.bytes(4)?;
			}
			5 | 6 => {
				reader.bytes(8)?;
				index += 1;
			}
			_ => return None,
		}
		index += 1;
	}
	let name = |index: u16| utf8.get(&index).cloned().unwrap_or_default();
	let class_name = |index: u16| {
		classes
			.get(&index)
			.map_or_else(String::new, |at| name(*at).replace('/', "."))
	};
	reader.u16()?;
	let this = class_name(reader.u16()?);
	let parent = class_name(reader.u16()?);
	let interfaces: Vec<String> = (0..reader.u16()?)
		.map(|_| reader.u16().map(class_name))
		.collect::<Option<_>>()?;
	let mut out = format!("class {this} extends {parent}");
	if !interfaces.is_empty() {
		let _ = write!(out, " implements {}", interfaces.join(", "));
	}
	for (label, method) in [("fields", false), ("methods", true)] {
		let _ = write!(out, "\n{label}:");
		for _ in 0..reader.u16()? {
			let flags = reader.u16()?;
			let member = name(reader.u16()?);
			let descriptor = name(reader.u16()?);
			for _ in 0..reader.u16()? {
				reader.u16()?;
				let len = reader.u32()?;
				reader.bytes(usize::try_from(len).ok()?)?;
			}
			let words = access(flags, method);
			let words = if words.is_empty() {
				words
			} else {
				format!("{words} ")
			};
			let _ = write!(out, "\n  {words}{member} {descriptor}");
		}
	}
	Some(out)
}

impl Mods {
	pub fn new(http: Client, root: PathBuf, decompiler: Option<PathBuf>) -> Self {
		let absolute = |path: PathBuf| absolute(&path).unwrap_or(path);
		Self {
			http,
			root: absolute(root),
			decompiler: decompiler.map(absolute),
		}
	}

	async fn modrinth(&self, source: &Source<'_>) -> Result<(String, String), String> {
		if !valid_project(source.project) {
			return Err(
				"mod must be a Modrinth slug or id, or a cdn.modrinth.com or GitHub \
				 release link"
					.to_owned(),
			);
		}
		let mut request = self
			.http
			.get(format!("{MODRINTH}/project/{}/version", source.project))
			.header(header::USER_AGENT, USER_AGENT)
			.timeout(API_LIMIT);
		if let Some(loader) = source.loader.filter(|loader| !loader.is_empty()) {
			request = request.query(&[(
				"loaders",
				serde_json::json!([loader.to_lowercase()]).to_string(),
			)]);
		}
		if let Some(mc) = source.mc_version.filter(|mc| !mc.is_empty()) {
			request =
				request.query(&[("game_versions", serde_json::json!([mc]).to_string())]);
		}
		let response = request.send().await.map_err(|error| {
			format!("couldn't reach Modrinth: {}", error.without_url())
		})?;
		if response.status() == StatusCode::NOT_FOUND {
			return Err(format!("There's no Modrinth project {}", source.project));
		}
		if !response.status().is_success() {
			return Err(format!("Modrinth answered {}", response.status()));
		}
		let versions: Vec<Value> = response
			.json()
			.await
			.map_err(|_| "Modrinth sent something unexpected".to_owned())?;
		let text = |value: &Value, key: &str| {
			value
				.get(key)
				.and_then(Value::as_str)
				.unwrap_or_default()
				.to_owned()
		};
		let picked = match source.version.filter(|version| !version.is_empty()) {
			Some(wanted) => {
				let core = wanted.split('+').next().unwrap_or(wanted);
				versions
					.iter()
					.find(|version| {
						text(version, "version_number") == wanted
							|| text(version, "id") == wanted
					})
					.or_else(|| {
						let mut near = versions.iter().filter(|version| {
							text(version, "version_number")
								.split(['-', '+', '_'])
								.any(|part| part == core)
						});
						near.next().filter(|_| near.next().is_none())
					})
			}
			None => versions.first(),
		};
		let Some(picked) = picked else {
			let known: Vec<String> = versions
				.iter()
				.take(15)
				.map(|version| text(version, "version_number"))
				.collect();
			return Err(if known.is_empty() {
				"No version of that mod matches this Minecraft version and loader."
					.to_owned()
			} else {
				format!("No such version. Recent ones: {}", known.join(", "))
			});
		};
		let files = picked
			.get("files")
			.and_then(Value::as_array)
			.cloned()
			.unwrap_or_default();
		let file = files
			.iter()
			.find(|file| file.get("primary").and_then(Value::as_bool) == Some(true))
			.or_else(|| files.first())
			.ok_or("That version has no files.")?;
		let list = |key: &str| {
			picked
				.get(key)
				.and_then(Value::as_array)
				.into_iter()
				.flatten()
				.filter_map(Value::as_str)
				.collect::<Vec<_>>()
				.join(", ")
		};
		let label = format!(
			"{} {} ({}), for {} on {}",
			source.project,
			text(picked, "version_number"),
			text(file, "filename"),
			list("game_versions"),
			list("loaders")
		);
		Ok((text(file, "url"), label))
	}

	pub async fn search(
		&self,
		words: &str,
		mc_version: &str,
		loader: &str,
	) -> Result<String, String> {
		let words = words.trim();
		if words.is_empty() || words.chars().count() > MAX_SEARCH {
			return Err(format!("q must be 1 to {MAX_SEARCH} characters"));
		}
		let response = self
			.http
			.get(format!("{MODRINTH}/search"))
			.query(&[
				("query", words),
				("limit", "8"),
				("facets", &facets(mc_version, loader)),
			])
			.header(header::USER_AGENT, USER_AGENT)
			.timeout(API_LIMIT)
			.send()
			.await
			.map_err(|error| {
				format!("couldn't reach Modrinth: {}", error.without_url())
			})?;
		if !response.status().is_success() {
			return Err(format!("Modrinth answered {}", response.status()));
		}
		let found: Value = response
			.json()
			.await
			.map_err(|_| "Modrinth sent something unexpected".to_owned())?;
		Ok(search_results(&found))
	}

	async fn listed_repo(&self, project: &str) -> Option<Repo> {
		let project = project
			.strip_prefix("https://cdn.modrinth.com/data/")
			.and_then(|path| path.split('/').next())
			.unwrap_or(project);
		if !valid_project(project) {
			return github_repo(project).map(Repo::Linked);
		}
		let project: Value = self
			.http
			.get(format!("{MODRINTH}/project/{project}"))
			.header(header::USER_AGENT, USER_AGENT)
			.timeout(API_LIMIT)
			.send()
			.await
			.ok()?
			.json()
			.await
			.ok()?;
		github_repo(project.get("source_url")?.as_str()?).map(Repo::Source)
	}

	async fn jar(&self, source: &Source<'_>) -> Result<(PathBuf, String), String> {
		let (jar, mut label) = self.download(source).await?;
		let path = jar.clone();
		let repo = match task::spawn_blocking(move || jar_repo(&path)).await {
			Ok(Some(Repo::Source(repo))) => Some(Repo::Source(repo)),
			other => self
				.listed_repo(source.project.trim())
				.await
				.or(other.ok().flatten()),
		};
		let _ = match repo {
			Some(Repo::Source(repo)) => {
				write!(label, "\nPublic source on GitHub: {repo}")
			}
			Some(Repo::Linked(repo)) => write!(
				label,
				"\nGitHub repo, which may only hold issues and no source: {repo}"
			),
			None => Ok(()),
		};
		Ok((jar, label))
	}

	async fn download(&self, source: &Source<'_>) -> Result<(PathBuf, String), String> {
		let project = source.project.trim();
		let (url, label) = if project.starts_with("http") {
			(
				project.to_owned(),
				project.rsplit('/').next().unwrap_or(project).to_owned(),
			)
		} else {
			self.modrinth(source).await?
		};
		if !allowed_url(&url) {
			return Err(
				"Only cdn.modrinth.com files and GitHub release downloads can be read."
					.to_owned(),
			);
		}
		let path = self.root.join(format!("{}.jar", cache_name(&url)));
		if path.is_file() {
			if let Err(error) = File::options()
				.write(true)
				.open(&path)
				.and_then(|file| file.set_modified(SystemTime::now()))
			{
				tracing::warn!(path = %path.display(), %error, "couldn't stamp a mod jar");
			}
			return Ok((path, label));
		}
		let response = self
			.http
			.get(&url)
			.header(header::USER_AGENT, USER_AGENT)
			.timeout(DOWNLOAD_LIMIT)
			.send()
			.await
			.map_err(|error| {
				format!("couldn't download the jar: {}", error.without_url())
			})?;
		if !response.status().is_success() {
			return Err(format!("the download answered {}", response.status()));
		}
		let bytes = read_capped(response, MAX_JAR).await?;
		fs::create_dir_all(&self.root).map_err(|error| error.to_string())?;
		self.claim();
		let part = self.root.join(format!("{}.part", Uuid::now_v7()));
		fs::write(&part, bytes)
			.and_then(|()| fs::rename(&part, &path))
			.map_err(|error| {
				let _ = fs::remove_file(&part);
				error.to_string()
			})?;
		self.evict();
		Ok((path, label))
	}

	fn claim(&self) {
		let marker = self.root.join(OWNED);
		if !marker.is_file()
			&& fs::read_dir(&self.root).is_ok_and(|mut entries| entries.next().is_none())
			&& let Err(error) = fs::write(&marker, [])
		{
			tracing::warn!(path = %marker.display(), %error, "couldn't mark the mod jar folder");
		}
	}

	fn evict(&self) {
		if !self.root.join(OWNED).is_file() {
			tracing::warn!(dir = %self.root.display(), "the mod jar folder isn't the agent's, so old jars aren't removed");
			return;
		}
		for entry in fs::read_dir(&self.root).into_iter().flatten().flatten() {
			let path = entry.path();
			if cache_file(&entry.file_name().to_string_lossy())
				&& age(&path).is_some_and(|age| age > EVICT_AFTER)
				&& let Err(error) = fs::remove_file(&path)
			{
				tracing::warn!(path = %path.display(), %error, "couldn't remove an unused mod jar");
			}
		}
	}

	pub async fn inspect(&self, source: &Source<'_>) -> Result<String, String> {
		let (jar, label) = self.jar(source).await?;
		let body = task::spawn_blocking(move || inspect(&jar))
			.await
			.map_err(|error| error.to_string())??;
		Ok(format!("{label}\n{body}"))
	}

	pub async fn read(
		&self,
		source: &Source<'_>,
		path: &str,
		from: Option<u64>,
	) -> Result<String, String> {
		let (jar, label) = self.jar(source).await?;
		let path = path.to_owned();
		let from = from
			.and_then(|from| usize::try_from(from).ok())
			.unwrap_or(1);
		let body = task::spawn_blocking(move || read_file(&jar, &path, from))
			.await
			.map_err(|error| error.to_string())??;
		Ok(format!("{label}\n{body}"))
	}

	pub async fn decompile(
		&self,
		source: &Source<'_>,
		class: &str,
	) -> Result<String, String> {
		let class = class_path(class)
			.ok_or("class must be a class name such as com.example.mixin.FooMixin")?;
		let (jar, label) = self.jar(source).await?;
		let wanted = class.clone();
		let files = task::spawn_blocking(move || class_files(&jar, &wanted))
			.await
			.map_err(|error| error.to_string())??;
		let Some(decompiler) = &self.decompiler else {
			let outer = files.iter().find(|(name, _)| {
				name.trim_end_matches(".class")
					== class.rsplit('/').next().unwrap_or(&class)
			});
			let shape = outer
				.and_then(|(_, bytes)| signatures(bytes))
				.unwrap_or_default();
			return Ok(format!(
				"{label}\nThe decompiler isn't set up here, so this is only the class's \
				 shape.\n{shape}"
			));
		};
		let dir = std::env::temp_dir().join(format!("support-agent-{}", Uuid::now_v7()));
		let result = run_decompiler(decompiler, &dir, &files).await;
		if let Err(error) = fs::remove_dir_all(&dir) {
			tracing::warn!(dir = %dir.display(), %error, "couldn't remove a decompiler folder");
		}
		result.map(|body| format!("{label}\n{body}"))
	}
}

async fn run_decompiler(
	decompiler: &Path,
	dir: &Path,
	files: &[(String, Vec<u8>)],
) -> Result<String, String> {
	let input = dir.join("in");
	let output = dir.join("out");
	fs::create_dir_all(&input)
		.and_then(|()| fs::create_dir_all(&output))
		.map_err(|error| error.to_string())?;
	for (name, bytes) in files {
		fs::write(input.join(name), bytes).map_err(|error| error.to_string())?;
	}
	let mut command = Command::new("java");
	command
		.arg("-Xmx512m")
		.arg("-jar")
		.arg(decompiler)
		.arg("--silent")
		.arg(&input)
		.arg(&output)
		.current_dir(dir)
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::piped())
		.kill_on_drop(true);
	let ran = timeout(DECOMPILE_LIMIT, command.output())
		.await
		.map_err(|_| "the decompiler took too long".to_owned())?
		.map_err(|error| format!("couldn't run java, is it on the path? {error}"))?;
	let source = fs::read_dir(&output)
		.into_iter()
		.flatten()
		.flatten()
		.find(|entry| {
			entry
				.path()
				.extension()
				.is_some_and(|extension| extension == "java")
		})
		.and_then(|entry| fs::read_to_string(entry.path()).ok());
	let Some(source) = source else {
		let stderr = String::from_utf8_lossy(&ran.stderr);
		tracing::info!(stderr = %stderr.chars().take(500).collect::<String>(), "the decompiler failed");
		return Err("The decompiler couldn't read that class.".to_owned());
	};
	let total = source.lines().count();
	let mut out: Vec<String> = source.lines().take(DECOMPILED_LINES).map(clip).collect();
	if total > DECOMPILED_LINES {
		out.push(format!("… {} more lines cut", total - DECOMPILED_LINES));
	}
	Ok(out.join("\n"))
}

#[cfg(test)]
mod tests {
	use uuid::Uuid;

	use super::{
		OWNED, Repo, allowed_url, cache_file, cache_name, class_path, facets, repo_in,
		search_results, signatures,
	};

	#[test]
	fn a_search_narrows_to_the_players_game_and_names_each_mod() {
		assert_eq!(facets("", " "), "[]");
		assert_eq!(
			facets("1.8.9", "Forge"),
			r#"[["versions:1.8.9"],["categories:forge"]]"#
		);
		let found = serde_json::json!({ "hits": [{
			"slug": "statsify", "title": "Mellow", "author": "Roxiun",
			"project_type": "mod", "downloads": 10340,
			"categories": ["forge"], "description": "BedWars stats in tab"
		}] });
		assert!(search_results(&found).ends_with(
			"statsify | Mellow by Roxiun | mod | 10340 downloads | forge | BedWars \
			 stats in tab"
		));
		assert!(search_results(&serde_json::json!({})).starts_with("Nothing"));
	}

	#[test]
	fn only_cache_files_are_evicted() {
		let jar = format!(
			"{}.jar",
			cache_name("https://cdn.modrinth.com/data/x/sodium.jar")
		);
		assert!(cache_file(&jar));
		assert!(cache_file(&format!("{}.part", Uuid::now_v7())));
		assert!(!cache_file("sodium.jar"));
		assert!(!cache_file(OWNED));
		assert!(!cache_file("notes.part"));
	}

	#[test]
	fn only_known_hosts_are_downloaded() {
		assert!(allowed_url(
			"https://cdn.modrinth.com/data/AANobbMI/versions/abc/sodium.jar"
		));
		assert!(allowed_url(
			"https://github.com/CaffeineMC/sodium/releases/download/v1/sodium.jar"
		));
		assert!(!allowed_url("http://cdn.modrinth.com/data/a/b.jar"));
		assert!(!allowed_url(
			"https://github.com/CaffeineMC/sodium/archive/main.zip"
		));
		assert!(!allowed_url(
			"https://github.com.evil.example/a/b/releases/download/v/x.jar"
		));
		assert!(!allowed_url(
			"https://cdn.modrinth.com@evil.example/data/x.jar"
		));
		assert!(!allowed_url("https://example.com/mod.jar"));
	}

	#[test]
	fn the_source_repo_comes_from_the_metadata() {
		let repo_in = |metadata| {
			repo_in(metadata).map(|repo| match repo {
				Repo::Source(repo) => format!("source {repo}"),
				Repo::Linked(repo) => format!("linked {repo}"),
			})
		};
		assert_eq!(
			repo_in(
				r#"{"contact": {"homepage": "https://modrinth.com/mod/x", "issues": "https://github.com/Owner/Mod/issues", "sources": "https://gitlab.com/a/b"}}"#
			)
			.as_deref(),
			Some("linked owner/mod")
		);
		assert_eq!(
			repo_in(r#"{"quilt_loader": {"metadata": {"contact": {"sources": "https://github.com/a/b.git"}}}}"#)
				.as_deref(),
			Some("source a/b")
		);
		assert_eq!(
			repo_in(r#"[{"modid": "x", "url": "https://github.com/a/b"}]"#).as_deref(),
			Some("linked a/b")
		);
		assert_eq!(
			repo_in(
				"license=\"MIT\"\nissueTrackerURL = \"https://github.com/a/b/issues\" #optional"
			)
			.as_deref(),
			Some("linked a/b")
		);
		assert_eq!(
			repo_in(
				r#"{"contact": {"sources": "https://github.com.evil.example/a/b", "homepage": "https://github.com/a"}}"#
			),
			None
		);
	}

	#[test]
	fn class_names_are_checked() {
		assert_eq!(class_path("a.b.Foo").as_deref(), Some("a/b/Foo"));
		assert_eq!(
			class_path("a/b/Foo$Inner.class").as_deref(),
			Some("a/b/Foo$Inner")
		);
		assert!(class_path("../../etc/passwd").is_none());
		assert!(class_path("/a/b").is_none());
	}

	#[test]
	fn class_shape_is_read() {
		let utf8 = |text: &str| {
			let mut entry = vec![1, 0, u8::try_from(text.len()).unwrap()];
			entry.extend_from_slice(text.as_bytes());
			entry
		};
		let mut class = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 65, 0, 9];
		for text in ["a/b/Foo", "java/lang/Object", "count", "I", "run", "()V"] {
			class.extend(utf8(text));
		}
		class.extend([7, 0, 1, 7, 0, 2]);
		class.extend([0, 0x21, 0, 7, 0, 8, 0, 0]);
		class.extend([0, 1, 0, 0x2, 0, 3, 0, 4, 0, 0]);
		class.extend([0, 1, 0, 0x9, 0, 5, 0, 6, 0, 1, 0, 3, 0, 0, 0, 2, 0xAB, 0xCD]);
		let shape = signatures(&class).expect("the class parses");
		assert_eq!(
			shape,
			"class a.b.Foo extends java.lang.Object\nfields:\n  private count \
			 I\nmethods:\n  public static run ()V"
		);
	}
}
