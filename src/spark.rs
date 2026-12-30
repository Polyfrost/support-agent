use std::{
	collections::{HashMap, HashSet, VecDeque},
	fmt::Write,
	hash::Hash,
	io::Read,
	iter,
	time::Duration,
};

use flate2::read::GzDecoder;
use reqwest::{Client, StatusCode, header};
use tokio::task::spawn_blocking;

use crate::{
	media::download,
	mods::{USER_AGENT, read_capped},
};

const USERCONTENT: &str = "https://spark-usercontent.lucko.me/";
const SAMPLER_TYPE: &str = "application/x-spark-sampler";
const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_FIELDS: usize = 1_000_000;
const MAX_NODES: usize = 500_000;
const MAX_AUDITED_HOOKS: usize = 64;
const DOWNLOAD_LIMIT: Duration = Duration::from_secs(45);
const BAD: &str = "the profile isn't a valid spark sampler file";
const TOO_BIG: &str = "The profile is too big to read.";
const GL_NATIVE: &str = "gl-native";
const NON_MOD: [&str; 3] = [GL_NATIVE, "jvm", "unknown"];
const ENGINE_PREFIXES: [&str; 6] = [
	"org.lwjgl",
	"com.mojang.blaze3d",
	"java.",
	"jdk.",
	"sun.",
	"it.unimi",
];
const HOOK_KINDS: [&str; 6] = [
	"wrapMethod",
	"wrapOperation",
	"wrapWithCondition",
	"handler",
	"redirect",
	"localvar",
];
const FAST_PATH: [&str; 11] = [
	"defer",
	"skip",
	"cull",
	"cache",
	"batch",
	"reuse",
	"fast",
	"optimi",
	"once",
	"ifchanged",
	"same",
];
const CHEAP_GL_CALLS: [&str; 7] = [
	"glBindFramebuffer",
	"glUseProgram",
	"glBindTexture",
	"glViewport",
	"glColorMask",
	"glFenceSync",
	"glDeleteSync",
];
const SMALL_PRIMITIVES: [&str; 9] = [
	"sky",
	"sun",
	"moon",
	"star",
	"disc",
	"blit",
	"quad",
	"fullscreen",
	"clear",
];
const CLIENT_THREADS: [&str; 2] = ["Render thread", "Client thread"];
const PASS_ANCHORS: [&str; 10] = [
	"Minecraft.renderFrame",
	"GameRenderer.render",
	"GameRenderer.renderLevel",
	"LevelRenderer.render",
	"FrameGraphBuilder.execute",
	"GameRenderer.extract",
	"Gui.extractRenderState",
	"GuiRenderer.render",
	"GpuSurface.present",
	"Minecraft.tick",
];
const WORLD_FRAMES: [&str; 2] = ["GameRenderer.renderLevel", "LevelRenderer.render"];
const LOBBY_FRAMES: [&str; 5] = [
	"processLobbyPost",
	"LobbyScene",
	"LobbyProps",
	"PolyPlusLobbyScreen",
	"TitleScreen",
];
const ROWS: usize = 12;
const MOD_LIST: usize = 250;

#[derive(Clone, Copy)]
enum Wire<'a> {
	Int(u64),
	Fixed(u64),
	Bytes(&'a [u8]),
}

#[derive(Default)]
struct Msg<'a>(Vec<(u64, Wire<'a>)>);

fn varint(data: &[u8], at: &mut usize) -> Result<u64, String> {
	let mut value = 0u64;
	for shift in (0..64).step_by(7) {
		let byte = *data.get(*at).ok_or(BAD)?;
		*at += 1;
		value |= u64::from(byte & 0x7f) << shift;
		if byte & 0x80 == 0 {
			return Ok(value);
		}
	}
	Err(BAD.to_owned())
}

fn take<'a>(data: &'a [u8], at: &mut usize, len: usize) -> Result<&'a [u8], String> {
	let end = at
		.checked_add(len)
		.filter(|end| *end <= data.len())
		.ok_or(BAD)?;
	let slice = &data[*at..end];
	*at = end;
	Ok(slice)
}

impl<'a> Msg<'a> {
	fn parse(data: &'a [u8]) -> Result<Self, String> {
		let mut fields = Vec::new();
		let mut at = 0;
		while at < data.len() {
			if fields.len() == MAX_FIELDS {
				return Err(TOO_BIG.to_owned());
			}
			let tag = varint(data, &mut at)?;
			let wire = match tag & 7 {
				0 => Wire::Int(varint(data, &mut at)?),
				1 => Wire::Fixed(u64::from_le_bytes(
					take(data, &mut at, 8)?.try_into().map_err(|_| BAD)?,
				)),
				2 => {
					let len = usize::try_from(varint(data, &mut at)?).map_err(|_| BAD)?;
					Wire::Bytes(take(data, &mut at, len)?)
				}
				5 => Wire::Fixed(u64::from(u32::from_le_bytes(
					take(data, &mut at, 4)?.try_into().map_err(|_| BAD)?,
				))),
				_ => return Err(BAD.to_owned()),
			};
			fields.push((tag >> 3, wire));
		}
		Ok(Self(fields))
	}

	fn all(&self, field: u64) -> impl Iterator<Item = Wire<'a>> + '_ {
		self.0
			.iter()
			.filter(move |(number, _)| *number == field)
			.map(|(_, wire)| *wire)
	}

	fn bytes(&self, field: u64) -> impl Iterator<Item = &'a [u8]> + '_ {
		self.all(field).filter_map(|wire| match wire {
			Wire::Bytes(bytes) => Some(bytes),
			_ => None,
		})
	}

	fn int(&self, field: u64) -> Option<u64> {
		self.all(field).find_map(|wire| match wire {
			Wire::Int(value) => Some(value),
			_ => None,
		})
	}

	fn double(&self, field: u64) -> Option<f64> {
		self.all(field).find_map(|wire| match wire {
			Wire::Fixed(bits) => Some(f64::from_bits(bits)),
			_ => None,
		})
	}

	fn text(&self, field: u64) -> Option<String> {
		self.bytes(field)
			.next()
			.map(|bytes| String::from_utf8_lossy(bytes).into_owned())
	}

	fn msg(&self, field: u64) -> Msg<'a> {
		self.bytes(field)
			.next()
			.and_then(|bytes| Msg::parse(bytes).ok())
			.unwrap_or_default()
	}

	fn doubles(&self, field: u64) -> Vec<f64> {
		let mut out = Vec::new();
		for wire in self.all(field) {
			match wire {
				Wire::Bytes(packed) => out.extend(
					packed
						.as_chunks::<8>()
						.0
						.iter()
						.map(|chunk| f64::from_le_bytes(*chunk)),
				),
				Wire::Fixed(bits) => out.push(f64::from_bits(bits)),
				Wire::Int(_) => {}
			}
		}
		out
	}

	fn varints(&self, field: u64) -> Vec<u64> {
		let mut out = Vec::new();
		for wire in self.all(field) {
			match wire {
				Wire::Bytes(packed) => {
					let mut at = 0;
					while let Ok(value) = varint(packed, &mut at) {
						out.push(value);
					}
				}
				Wire::Int(value) => out.push(value),
				Wire::Fixed(_) => {}
			}
		}
		out
	}

	fn map(&self, field: u64) -> Vec<(String, Msg<'a>)> {
		self.bytes(field)
			.filter_map(|entry| Msg::parse(entry).ok())
			.map(|entry| (entry.text(1).unwrap_or_default(), entry))
			.collect()
	}

	fn strings(&self, field: u64) -> HashMap<String, String> {
		self.map(field)
			.into_iter()
			.map(|(key, entry)| (key, entry.text(2).unwrap_or_default()))
			.collect()
	}
}

struct Sources {
	class: HashMap<String, String>,
	method: HashMap<String, String>,
	line: HashMap<String, String>,
}

impl Sources {
	fn of(&self, class: &str, method: &str, desc: Option<&str>, line: u64) -> String {
		let found = desc
			.filter(|desc| !desc.is_empty())
			.and_then(|desc| self.method.get(&format!("{class};{method};{desc}")))
			.or_else(|| {
				(line != 0)
					.then(|| self.line.get(&format!("{class};{line}")))
					.flatten()
			})
			.or_else(|| self.class.get(class));
		if let Some(found) = found {
			return found.clone();
		}
		if class.starts_with("net.minecraft") || class.starts_with("com.mojang") {
			"minecraft"
		} else if class.starts_with("org.lwjgl") {
			GL_NATIVE
		} else if matches!(class.split('.').next(), Some("java" | "jdk" | "sun")) {
			"jvm"
		} else {
			"unknown"
		}
		.to_owned()
	}
}

fn hook_of(method: &str) -> Option<(String, String)> {
	let parts: Vec<&str> = method.split('$').collect();
	let kind_ok = HOOK_KINDS.contains(&parts[0])
		|| parts[0]
			.strip_prefix("modify")
			.is_some_and(|rest| rest.chars().all(|c| c.is_ascii_alphabetic()));
	(parts.len() >= 4
		&& kind_ok
		&& !parts[1].is_empty()
		&& parts[1]
			.chars()
			.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
		&& !parts[2].is_empty()
		&& !parts[3].is_empty())
	.then(|| (parts[2].to_owned(), parts[3].to_owned()))
}

fn contains_any(text: &str, needles: &[&str]) -> bool {
	let text = text.to_lowercase();
	needles
		.iter()
		.any(|needle| text.contains(&needle.to_lowercase()))
}

fn last_segment(class: &str) -> &str {
	class.rsplit('.').next().unwrap_or(class)
}

struct Thread {
	wall: f64,
	total: Vec<f64>,
	own: Vec<f64>,
	kids: Vec<Vec<usize>>,
	parent: Vec<Option<usize>>,
	class: Vec<String>,
	method: Vec<String>,
	source: Vec<String>,
	class_source: Vec<Option<String>>,
	hook: Vec<Option<(String, String)>>,
	hook_nested: Vec<bool>,
}

struct Pass {
	name: String,
	ms: f64,
	native: f64,
	owners: HashMap<String, f64>,
	hooks: HashMap<String, f64>,
}

struct HookRow {
	hook: String,
	on: String,
	pct: f64,
	through: f64,
	own: f64,
	flagged: bool,
}

fn ranked(map: HashMap<String, f64>) -> Vec<(String, f64)> {
	let mut rows: Vec<(String, f64)> = map.into_iter().collect();
	rows.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
	rows
}

impl Thread {
	fn build(node: &Msg, sources: &Sources) -> Result<Self, String> {
		if node.bytes(3).nth(MAX_NODES).is_some() {
			return Err(TOO_BIG.to_owned());
		}
		let nodes = node
			.bytes(3)
			.map(Msg::parse)
			.collect::<Result<Vec<_>, _>>()?;
		let count = nodes.len();
		let total: Vec<f64> = nodes
			.iter()
			.map(|node| node.doubles(8).iter().sum())
			.collect();
		let raw_kids: Vec<Vec<usize>> = nodes
			.iter()
			.map(|node| {
				node.varints(9)
					.into_iter()
					.filter_map(|kid| usize::try_from(kid).ok())
					.filter(|kid| *kid < count)
					.collect()
			})
			.collect();
		let mut has_parent = vec![false; count];
		for kid in raw_kids.iter().flatten() {
			has_parent[*kid] = true;
		}
		let mut seen = vec![false; count];
		let mut kids = vec![Vec::new(); count];
		let mut queue: VecDeque<usize> =
			(0..count).filter(|at| !has_parent[*at]).collect();
		for root in &queue {
			seen[*root] = true;
		}
		while let Some(at) = queue.pop_front() {
			for &kid in &raw_kids[at] {
				if !seen[kid] {
					seen[kid] = true;
					kids[at].push(kid);
					queue.push_back(kid);
				}
			}
		}
		let mut parent = vec![None; count];
		for (at, list) in kids.iter().enumerate() {
			for kid in list {
				parent[*kid] = Some(at);
			}
		}
		let own: Vec<f64> = (0..count)
			.map(|at| total[at] - kids[at].iter().map(|kid| total[*kid]).sum::<f64>())
			.collect();
		let class: Vec<String> = nodes
			.iter()
			.map(|node| node.text(3).unwrap_or_default())
			.collect();
		let method: Vec<String> = nodes
			.iter()
			.map(|node| node.text(4).unwrap_or_default())
			.collect();
		let source = nodes
			.iter()
			.enumerate()
			.map(|(at, node)| {
				sources.of(
					&class[at],
					&method[at],
					node.text(7).as_deref(),
					node.int(6).unwrap_or(0),
				)
			})
			.collect();
		let self_total: f64 = own.iter().filter(|ms| **ms > 0.0).sum();
		let wall: f64 = node.doubles(4).iter().sum();
		let mut thread = Self {
			wall: if wall > 0.0 { wall } else { self_total },
			class_source: class
				.iter()
				.map(|name| sources.class.get(name).cloned())
				.collect(),
			hook: method.iter().map(|name| hook_of(name)).collect(),
			total,
			own,
			kids,
			parent,
			class,
			method,
			source,
			hook_nested: Vec::new(),
		};
		thread.hook_nested = thread.repeats(|at| thread.hook[at].as_ref());
		Ok(thread)
	}

	fn len(&self) -> usize {
		self.total.len()
	}

	fn pct(&self, ms: f64) -> f64 {
		if self.wall > 0.0 {
			100.0 * ms / self.wall
		} else {
			0.0
		}
	}

	fn short(&self, at: usize) -> String {
		let class = last_segment(&self.class[at]);
		format!(
			"{}.{}",
			if class.is_empty() { "?" } else { class },
			self.method[at]
		)
	}

	fn hook_name(&self, at: usize) -> Option<String> {
		self.hook[at]
			.as_ref()
			.map(|(owner, name)| format!("{owner}${name}"))
	}

	fn is_glue(&self, at: usize) -> bool {
		self.class[at].contains("$$Lambda")
			|| self.method[at].contains("mixinextras$bridge")
	}

	fn is_engine(&self, at: usize) -> bool {
		ENGINE_PREFIXES
			.iter()
			.any(|prefix| self.class[at].starts_with(prefix))
			|| self.is_glue(at)
	}

	fn ancestors(&self, at: usize) -> impl Iterator<Item = usize> + '_ {
		iter::successors(self.parent[at], |parent| self.parent[*parent])
	}

	fn repeats<K: Hash + Eq>(&self, key: impl Fn(usize) -> Option<K>) -> Vec<bool> {
		let mut out = vec![false; self.len()];
		let mut open: HashMap<K, usize> = HashMap::new();
		let mut stack: Vec<(usize, bool)> = (0..self.len())
			.filter(|at| self.parent[*at].is_none())
			.map(|at| (at, false))
			.collect();
		while let Some((at, leaving)) = stack.pop() {
			let key = key(at);
			if leaving {
				if let Some(key) = key
					&& let Some(count) = open.get_mut(&key)
				{
					*count -= 1;
				}
				continue;
			}
			if let Some(key) = key {
				let count = open.entry(key).or_insert(0);
				out[at] = *count > 0;
				*count += 1;
			}
			stack.push((at, true));
			stack.extend(self.kids[at].iter().map(|kid| (*kid, false)));
		}
		out
	}

	fn subtree(&self, root: usize) -> Vec<usize> {
		let mut out = Vec::new();
		let mut stack = vec![root];
		while let Some(at) = stack.pop() {
			out.push(at);
			stack.extend(&self.kids[at]);
		}
		out
	}

	fn top_instances(&self, matches: impl Fn(usize) -> bool) -> Vec<usize> {
		let nested = self.repeats(|at| matches(at).then_some(()));
		(0..self.len())
			.filter(|at| matches(*at) && !nested[*at])
			.collect()
	}

	fn share(&self, matches: impl Fn(usize) -> bool) -> f64 {
		self.pct(
			self.top_instances(matches)
				.iter()
				.fold(0.0, |sum, at| sum + self.total[*at]),
		)
	}

	fn caller_chain(&self, at: usize, depth: usize, skip_hooks: bool) -> String {
		let mut out = Vec::new();
		for parent in self.ancestors(at) {
			if out.len() >= depth {
				break;
			}
			if self.is_engine(parent) {
				continue;
			}
			match self.hook_name(parent) {
				Some(hook) if !skip_hooks => out.push(format!("[{hook}]")),
				Some(_) => {}
				None => out.push(self.short(parent)),
			}
		}
		if out.is_empty() {
			"(root)".to_owned()
		} else {
			out.join(" <- ")
		}
	}

	fn by_source(&self) -> Vec<(String, f64)> {
		let mut map = HashMap::new();
		for at in (0..self.len()).filter(|at| self.own[*at] > 0.0) {
			*map.entry(self.source[at].clone()).or_insert(0.0) += self.own[at];
		}
		ranked(map)
	}

	fn top_self(&self) -> Vec<(String, f64)> {
		let mut map = HashMap::new();
		for at in (0..self.len()).filter(|at| self.own[*at] > 0.0) {
			*map.entry(format!("{} [{}]", self.short(at), self.source[at]))
				.or_insert(0.0) += self.own[at];
		}
		ranked(map)
	}

	fn top_total(&self) -> Vec<(String, f64)> {
		let mut ids: HashMap<String, usize> = HashMap::new();
		let key: Vec<usize> = (0..self.len())
			.map(|at| {
				let next = ids.len();
				*ids.entry(format!("{} [{}]", self.short(at), self.source[at]))
					.or_insert(next)
			})
			.collect();
		let nested = self.repeats(|at| Some(key[at]));
		let mut sums = vec![0.0; ids.len()];
		for at in 0..self.len() {
			if !self.is_glue(at) && !nested[at] {
				sums[key[at]] += self.total[at];
			}
		}
		let map = ids
			.into_iter()
			.map(|(name, id)| (name, sums[id]))
			.filter(|(_, ms)| self.pct(*ms) < 90.0)
			.collect();
		ranked(map)
	}

	fn pass_name(&self, root: usize) -> String {
		let mut queue = VecDeque::from([root]);
		let mut seen = 0;
		while let Some(at) = queue.pop_front() {
			if seen >= 4000 {
				break;
			}
			seen += 1;
			if let Some(name) =
				self.method[at].split("lambda$add").nth(1).and_then(|rest| {
					let end = rest
						.char_indices()
						.skip(1)
						.find(|(at, _)| rest[*at..].starts_with("Pass"))?
						.0;
					let name = &rest[..end];
					name.chars()
						.all(|c| c.is_alphanumeric() || c == '_')
						.then(|| name.to_owned())
				}) {
				return name;
			}
			queue.extend(&self.kids[at]);
		}
		let class = last_segment(&self.class[root]);
		let class = class.split("$$Lambda").next().unwrap_or(class);
		if class.is_empty() {
			self.short(root)
		} else {
			class.to_owned()
		}
	}

	fn owner_costs(&self, root: usize) -> (HashMap<String, f64>, f64) {
		let mut costs = HashMap::new();
		let mut native = 0.0;
		let mut stack = vec![(root, self.source[root].clone())];
		while let Some((at, mut owner)) = stack.pop() {
			if let Some((hook_owner, _)) = &self.hook[at] {
				owner.clone_from(hook_owner);
			} else if self.method[at].contains("mixinextras$wrapped")
				|| self.method[at].contains("mixinextras$bridge")
			{
				owner = if self.class[at].starts_with("net.minecraft")
					|| self.class[at].starts_with("com.mojang")
				{
					"minecraft".to_owned()
				} else {
					self.source[at].clone()
				};
			} else if !self.is_engine(at) && !NON_MOD.contains(&self.source[at].as_str())
			{
				owner.clone_from(&self.source[at]);
			}
			if self.own[at] > 0.0 {
				*costs.entry(owner.clone()).or_insert(0.0) += self.own[at];
				if self.source[at] == GL_NATIVE {
					native += self.own[at];
				}
			}
			stack.extend(self.kids[at].iter().map(|kid| (*kid, owner.clone())));
		}
		(costs, native)
	}

	fn hooks_in(&self, root: usize, min_ms: f64) -> HashMap<String, f64> {
		let mut found = HashMap::new();
		for at in self.subtree(root) {
			if let Some(hook) = &self.hook[at]
				&& self.total[at] >= min_ms
				&& !self.hook_nested[at]
			{
				*found.entry(format!("{}${}", hook.0, hook.1)).or_insert(0.0) +=
					self.total[at];
			}
		}
		found
	}

	fn passes(&self) -> (Vec<(&'static str, f64)>, Vec<Pass>) {
		let anchors = PASS_ANCHORS
			.iter()
			.filter_map(|name| {
				let tops = self.top_instances(|at| self.short(at) == *name);
				(!tops.is_empty()).then(|| {
					(*name, self.pct(tops.iter().map(|at| self.total[*at]).sum()))
				})
			})
			.collect();
		let mut passes: Vec<Pass> = Vec::new();
		for graph in
			self.top_instances(|at| self.short(at) == "FrameGraphBuilder.execute")
		{
			for &kid in &self.kids[graph] {
				if self.pct(self.total[kid]) < 0.5 {
					continue;
				}
				let name = self.pass_name(kid);
				let (costs, native) = self.owner_costs(kid);
				let hooks = self.hooks_in(kid, 0.005 * self.wall);
				let at = passes
					.iter()
					.position(|pass| pass.name == name)
					.unwrap_or_else(|| {
						passes.push(Pass {
							name,
							ms: 0.0,
							native: 0.0,
							owners: HashMap::new(),
							hooks: HashMap::new(),
						});
						passes.len() - 1
					});
				let pass = &mut passes[at];
				pass.ms += self.total[kid];
				pass.native += native;
				for (owner, ms) in costs {
					*pass.owners.entry(owner).or_insert(0.0) += ms;
				}
				for (hook, ms) in hooks {
					*pass.hooks.entry(hook).or_insert(0.0) += ms;
				}
			}
		}
		passes.sort_by(|a, b| b.ms.total_cmp(&a.ms));
		(anchors, passes)
	}

	fn owns_class(&self, at: usize, owner: &str) -> bool {
		match &self.class_source[at] {
			Some(source) => source == owner,
			None => format!(".{}", self.class[at])
				.to_lowercase()
				.contains(&format!(".{}.", owner.replace(['-', '_'], "")).to_lowercase()),
		}
	}

	fn own_time(&self, root: usize, owner: &str) -> f64 {
		let mut sum = 0.0;
		let mut stack = vec![root];
		while let Some(at) = stack.pop() {
			if self.hook[at]
				.as_ref()
				.is_some_and(|(hook_owner, _)| hook_owner == owner)
				|| self.owns_class(at, owner)
			{
				sum += self.total[at];
			} else {
				stack.extend(&self.kids[at]);
			}
		}
		sum
	}

	fn audit_hooks(&self, min_pct: f64) -> Vec<HookRow> {
		let mut order: Vec<&(String, String)> = Vec::new();
		let mut tops: HashMap<&(String, String), Vec<usize>> = HashMap::new();
		for at in 0..self.len() {
			if let Some(hook) = &self.hook[at]
				&& !self.hook_nested[at]
			{
				tops.entry(hook)
					.or_insert_with(|| {
						order.push(hook);
						Vec::new()
					})
					.push(at);
			}
		}
		let mut ranked: Vec<(&(String, String), f64)> = order
			.into_iter()
			.map(|hook| (hook, tops[hook].iter().map(|at| self.total[*at]).sum()))
			.filter(|(_, inclusive)| *inclusive > 0.0 && self.pct(*inclusive) >= min_pct)
			.collect();
		ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
		ranked.truncate(MAX_AUDITED_HOOKS);
		let mut rows = Vec::new();
		for (hook, inclusive) in ranked {
			let nodes = &tops[hook];
			let (mut original, mut own) = (0.0, 0.0);
			for &root in nodes {
				let mut stack: Vec<(usize, bool)> =
					self.kids[root].iter().map(|kid| (*kid, false)).collect();
				while let Some((at, bridged)) = stack.pop() {
					if self.hook[at].as_ref() == Some(hook) || self.is_glue(at) {
						let bridged =
							bridged || self.method[at].contains("mixinextras$bridge");
						stack.extend(self.kids[at].iter().map(|kid| (*kid, bridged)));
						continue;
					}
					if bridged || self.method[at].contains("mixinextras$wrapped") {
						original += self.total[at];
					}
					own += self.own_time(at, &hook.0);
				}
			}
			let through = original / inclusive;
			let own = own / inclusive;
			rows.push(HookRow {
				hook: format!("{}${}", hook.0, hook.1),
				on: last_segment(&self.class[nodes[0]]).to_owned(),
				pct: self.pct(inclusive),
				through,
				own,
				flagged: through >= 0.95
					&& own < 0.2 && contains_any(&hook.1, &FAST_PATH),
			});
		}
		rows.sort_by(|a, b| b.flagged.cmp(&a.flagged).then(b.pct.total_cmp(&a.pct)));
		rows
	}

	fn gl_anomalies(&self) -> Vec<(String, String, &'static str, f64)> {
		let mut found: HashMap<(String, String), (f64, &'static str)> = HashMap::new();
		for at in 0..self.len() {
			if self.source[at] != GL_NATIVE || self.own[at] <= 0.0 {
				continue;
			}
			let call = &self.method[at];
			let pct = self.pct(self.own[at]);
			let (caller, kind) =
				if CHEAP_GL_CALLS.iter().any(|cheap| call.starts_with(cheap))
					&& pct >= 0.25
				{
					(self.caller_chain(at, 2, true), "cheap call")
				} else if call.contains("Draw") && pct >= 1.0 {
					let caller = self.caller_chain(at, 1, true);
					if !contains_any(&caller, &SMALL_PRIMITIVES) {
						continue;
					}
					(caller, "small primitive")
				} else {
					continue;
				};
			found
				.entry((self.short(at), caller))
				.or_insert((0.0, kind))
				.0 += self.own[at];
		}
		let mut rows: Vec<_> = found
			.into_iter()
			.map(|((call, caller), (ms, kind))| (call, caller, kind, self.pct(ms)))
			.filter(|row| row.3 >= 0.5)
			.collect();
		rows.sort_by(|a, b| b.3.total_cmp(&a.3));
		rows.truncate(8);
		rows
	}
}

fn gb(bytes: Option<u64>) -> String {
	#[expect(clippy::cast_precision_loss, reason = "display only")]
	bytes.filter(|bytes| *bytes > 0).map_or_else(
		|| "?".to_owned(),
		|bytes| format!("{:.1}", bytes as f64 / 1e9),
	)
}

fn integrated_gpu(cpu: &str) -> bool {
	let lower = cpu.to_lowercase();
	if lower
		.split("apple m")
		.skip(1)
		.any(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
	{
		return true;
	}
	lower
		.split(|c: char| !c.is_ascii_alphanumeric())
		.any(|token| {
			let digits_before = |end: usize| {
				token[..end]
					.chars()
					.rev()
					.take_while(char::is_ascii_digit)
					.count() >= 4
			};
			let bytes = token.as_bytes();
			let n = bytes.len();
			(n >= 2
				&& bytes[n - 2] == b'g'
				&& bytes[n - 1].is_ascii_digit()
				&& digits_before(n - 2))
				|| (n >= 1 && matches!(bytes[n - 1], b'u' | b'y') && digits_before(n - 1))
		})
}

fn is_library(name: &str, authored: bool) -> bool {
	let parts: Vec<&str> = name.split('_').collect();
	let snake = !authored
		&& parts.len() >= 3
		&& parts[..2].iter().all(|part| {
			!part.is_empty()
				&& part
					.chars()
					.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
		});
	let fabric_api = name
		.strip_prefix("fabric-")
		.and_then(|rest| rest.rsplit_once("-v"))
		.is_some_and(|(head, version)| {
			!head.is_empty()
				&& !version.is_empty()
				&& version.chars().all(|c| c.is_ascii_digit())
		});
	snake
		|| fabric_api
		|| matches!(name, "java" | "minecraft" | "fabricloader" | "mixinextras")
}

fn jvm_flags(args: &str) -> String {
	let plain = |text: &str| {
		!text.is_empty() && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '.')
	};
	let number = |text: &str| {
		let digits = text
			.strip_suffix(['k', 'K', 'm', 'M', 'g', 'G'])
			.unwrap_or(text);
		digits.starts_with(|c: char| c.is_ascii_digit())
			&& digits.chars().all(|c| c.is_ascii_digit() || c == '.')
	};
	args.split_whitespace()
		.filter(|flag| {
			if let Some(size) = flag
				.strip_prefix("-Xmx")
				.or_else(|| flag.strip_prefix("-Xms"))
				.or_else(|| flag.strip_prefix("-Xmn"))
				.or_else(|| flag.strip_prefix("-Xss"))
			{
				return number(size);
			}
			let Some(option) = flag.strip_prefix("-XX:") else {
				return false;
			};
			match option.split_once('=') {
				Some((name, value)) => plain(name) && number(value),
				None => plain(option.trim_start_matches(['+', '-'])),
			}
		})
		.collect::<Vec<_>>()
		.join(" ")
}

fn system_lines(out: &mut String, meta: &Msg) {
	let system = meta.msg(9);
	let heap = meta.msg(8).msg(1).msg(1);
	let cpu = system.msg(1);
	let mut bits = Vec::new();
	if let Some(model) = cpu.text(4).filter(|model| !model.trim().is_empty()) {
		let mut cleaned = model
			.replace("(R)", "")
			.replace("(TM)", "")
			.replace("CPU", "");
		if let Some(at) = cleaned.find('@') {
			cleaned.truncate(at);
		}
		bits.push(format!(
			"CPU {} ({} threads, process {:.0}%)",
			cleaned.split_whitespace().collect::<Vec<_>>().join(" "),
			cpu.int(1)
				.map_or_else(|| "?".to_owned(), |threads| threads.to_string()),
			100.0 * cpu.msg(2).double(1).unwrap_or(0.0)
		));
	}
	let ram = system.msg(2).msg(1);
	let (used, total) = (ram.int(1), ram.int(2));
	if let (Some(used), Some(total)) = (used, total.filter(|total| *total > 0)) {
		#[expect(clippy::cast_precision_loss, reason = "display only")]
		let share = 100.0 * used as f64 / total as f64;
		bits.push(format!(
			"RAM {}/{} GB ({share:.0}%)",
			gb(Some(used)),
			gb(Some(total))
		));
	}
	if heap.int(4).is_some() {
		bits.push(format!(
			"heap {}/{}/{} GB used/committed/max",
			gb(heap.int(1)),
			gb(heap.int(2)),
			gb(heap.int(4))
		));
	}
	let java = system.msg(6);
	if let Some(version) = java.text(2) {
		bits.push(format!(
			"Java {version} ({})",
			java.text(1).unwrap_or_default()
		));
	}
	let jvm = system.msg(9);
	if let Some(name) = jvm.text(1) {
		bits.push(format!("{name} {}", jvm.text(3).unwrap_or_default()));
	}
	let os = system.msg(5);
	if let Some(name) = os.text(2) {
		bits.push(format!(
			"{name} {} ({})",
			os.text(3).unwrap_or_default(),
			os.text(1).unwrap_or_default()
		));
	}
	if let Some(uptime) = system.int(7) {
		bits.push(format!("uptime {}m", uptime / 60_000));
	}
	if !bits.is_empty() {
		let _ = writeln!(
			out,
			"system: {}. GPU isn't recorded by spark.",
			bits.join(", ")
		);
	}
	let flags = jvm_flags(&java.text(4).unwrap_or_default());
	if !flags.is_empty() {
		let _ = writeln!(out, "jvm flags: {flags}");
	}
	let gc = |map: Vec<(String, Msg)>, total_time: bool| -> Vec<(String, u64, f64)> {
		map.into_iter()
			.filter_map(|(name, entry)| {
				let value = entry.msg(2);
				let count = value.int(1).filter(|count| *count > 0)?;
				#[expect(clippy::cast_precision_loss, reason = "display only")]
				let ms = value.double(2).unwrap_or(0.0)
					* if total_time { count as f64 } else { 1.0 };
				Some((name, count, ms))
			})
			.collect()
	};
	let since_start = gc(system.map(3), false);
	if !since_start.is_empty() {
		let rows: Vec<String> = since_start
			.iter()
			.map(|(name, count, avg)| format!("{name} {count}x/{avg:.0}ms avg"))
			.collect();
		let _ = writeln!(out, "gc since jvm start: {}", rows.join(", "));
	}
	let during = gc(meta.msg(8).map(2), true);
	if !during.is_empty() {
		let rows: Vec<String> = during
			.iter()
			.map(|(name, count, ms)| format!("{name} {count}x/{ms:.0}ms"))
			.collect();
		let _ = writeln!(out, "gc during capture: {}", rows.join(", "));
	}
	if let Some(model) = cpu.text(4)
		&& integrated_gpu(&model)
	{
		out.push_str(
			"hint: mobile-class CPU, so the GPU is likely integrated: expect \
			 fill-rate/overdraw sensitivity (inference)\n",
		);
	}
	if let (Some(used), Some(total)) = (used, total.filter(|total| *total > 0)) {
		#[expect(clippy::cast_precision_loss, reason = "display only")]
		let share = used as f64 / total as f64;
		if share >= 0.85 {
			let _ = writeln!(out, "hint: physical RAM {:.0}% used", share * 100.0);
		}
	}
	for (name, count, avg) in since_start {
		if contains_any(&name, &["old", "marksweep", "major"]) {
			let _ = writeln!(
				out,
				"hint: {name} ran {count}x since JVM start (avg {avg:.0} ms): possible \
				 stutter source"
			);
		}
	}
}

fn rows(out: &mut String, title: &str, thread: &Thread, rows: &[(String, f64)]) {
	let _ = writeln!(out, "\n{title}");
	for (name, ms) in rows.iter().take(ROWS) {
		let _ = writeln!(out, "  {:6.2}%  {name}", thread.pct(*ms));
	}
}

fn location(out: &mut String, thread: &Thread) {
	let lobby = thread.share(|at| {
		LOBBY_FRAMES.iter().any(|frame| {
			thread.class[at].contains(frame) || thread.method[at].contains(frame)
		})
	});
	let world = thread.share(|at| WORLD_FRAMES.contains(&thread.short(at).as_str()));
	let verdict = if lobby >= 50.0 || (lobby >= 10.0 && world < 5.0) {
		"MOSTLY MAIN MENU / LOBBY, not in a world. If the complaint is in-world FPS, ask \
		 for a new profile taken in a world and don't blame lobby costs"
	} else if lobby >= 5.0 {
		"partly main menu / lobby. Weigh findings by where the player was"
	} else if world > 0.0 {
		"in a world"
	} else {
		"unknown: no world frames matched (profiles from before 26.1 use obfuscated \
		 names, so this says nothing about where the player was)"
	};
	let _ = writeln!(
		out,
		"where: {verdict} (menu/lobby frames {lobby:.1}%, world rendering {world:.1}%)"
	);
}

fn client_sections(out: &mut String, thread: &Thread) {
	let (anchors, passes) = thread.passes();
	if !anchors.is_empty() {
		let row: Vec<String> = anchors
			.iter()
			.map(|(name, pct)| format!("{name} {pct:.1}"))
			.collect();
		let _ = writeln!(out, "\nframe breakdown (inclusive %): {}", row.join(", "));
	}
	if !passes.is_empty() {
		out.push_str(
			"render passes (cost by owner, GL natives charged to the caller):\n",
		);
		for pass in passes.into_iter().take(8) {
			let owners: Vec<String> = ranked(pass.owners)
				.into_iter()
				.map(|(owner, ms)| (owner, thread.pct(ms)))
				.filter(|(_, pct)| *pct >= 0.1)
				.take(6)
				.map(|(owner, pct)| format!("{owner} {pct:.2}"))
				.collect();
			let hooks: Vec<String> = ranked(pass.hooks)
				.into_iter()
				.take(5)
				.map(|(hook, ms)| format!("{hook} {:.1}", thread.pct(ms)))
				.collect();
			let _ = writeln!(
				out,
				"  {} {:.2}%  gl-native {:.1}  [{}]{}",
				pass.name,
				thread.pct(pass.ms),
				thread.pct(pass.native),
				owners.join(", "),
				if hooks.is_empty() {
					String::new()
				} else {
					format!("  hooks: {}", hooks.join(", "))
				}
			);
		}
	}
}

fn report(id: &str, data: &[u8]) -> Result<String, String> {
	let top = Msg::parse(data)?;
	let meta = top.msg(1);
	let sources = Sources {
		class: top.strings(3),
		method: top.strings(4),
		line: top.strings(5),
	};
	let platform = meta.msg(7);
	let stats = meta.msg(8);
	let mut out = String::new();
	let kind = match platform.int(1).unwrap_or(0) {
		1 => "client",
		2 => "proxy",
		3 => "application",
		_ => "server",
	};
	let _ = writeln!(
		out,
		"spark profile {id}: {} {}, MC {}, {kind}",
		platform.text(2).unwrap_or_else(|| "?".to_owned()),
		platform.text(3).unwrap_or_default(),
		platform.text(4).unwrap_or_else(|| "?".to_owned())
	);
	let mut capture = Vec::new();
	if let (Some(start), Some(end)) = (meta.int(2), meta.int(11)) {
		#[expect(clippy::cast_precision_loss, reason = "display only")]
		let seconds = end.saturating_sub(start) as f64 / 1000.0;
		capture.push(format!("{seconds:.0}s"));
	}
	#[expect(clippy::cast_precision_loss, reason = "display only")]
	let interval = meta.int(3).unwrap_or(0) as f64 / 1000.0;
	let is_async_sampler = meta.int(16) == Some(1);
	capture.push(format!(
		"{} sampler every {interval}ms",
		if is_async_sampler { "async" } else { "java" }
	));
	let sampler = meta.int(15).unwrap_or(0);
	let not_cpu = sampler != 0;
	match sampler {
		0 => {}
		1 => capture.push(
			"ALLOCATION profile: every % below is bytes allocated, not time".to_owned(),
		),
		_ => capture.push(
			"LOCK profile: every % below is time waiting on locks, not CPU time"
				.to_owned(),
		),
	}
	if let Some(tps) = stats.msg(4).double(1) {
		capture.push(format!("tps {tps:.1}"));
	}
	let mspt = stats.msg(5).msg(1);
	if let Some(mean) = mspt.double(1) {
		capture.push(format!(
			"mspt {mean:.2} avg / {:.0} max",
			mspt.double(2).unwrap_or(0.0)
		));
	}
	if let Some(entities) = stats.msg(8).int(1) {
		capture.push(format!("entities {entities}"));
	}
	let _ = writeln!(out, "capture: {}", capture.join(", "));
	system_lines(&mut out, &meta);
	if !is_async_sampler {
		let _ = writeln!(out, "hint: java sampler in use; beware of safepoint bias");
	}

	let mut mods: Vec<(String, String, bool)> = meta
		.map(13)
		.into_iter()
		.map(|(name, entry)| {
			let info = entry.msg(2);
			let authored = info.text(3).is_some_and(|author| !author.is_empty());
			(name, info.text(2).unwrap_or_default(), authored)
		})
		.collect();
	if mods.is_empty() {
		let seen: HashSet<&String> = sources
			.class
			.values()
			.chain(sources.method.values())
			.chain(sources.line.values())
			.collect();
		mods = seen
			.into_iter()
			.map(|name| (name.clone(), String::new(), true))
			.collect();
	}
	mods.sort();
	let listed: Vec<String> = mods
		.iter()
		.filter(|(name, _, authored)| !is_library(name, *authored))
		.map(|(name, version, _)| {
			format!("{name} {}", version.chars().take(24).collect::<String>())
				.trim_end()
				.to_owned()
		})
		.collect();
	let _ = writeln!(
		out,
		"mods: {} loaded, {} without libraries: {}{}",
		mods.len(),
		listed.len(),
		listed
			.iter()
			.take(MOD_LIST)
			.cloned()
			.collect::<Vec<_>>()
			.join(", "),
		if listed.len() > MOD_LIST {
			format!(", … {} more", listed.len() - MOD_LIST)
		} else {
			String::new()
		}
	);

	let threads: Vec<Msg> = top
		.bytes(2)
		.filter_map(|thread| Msg::parse(thread).ok())
		.collect();
	let wall = |thread: &Msg| thread.doubles(4).iter().sum::<f64>();
	let names: Vec<String> = threads
		.iter()
		.map(|thread| thread.text(1).unwrap_or_default())
		.collect();
	let no_threads_advice = if is_async_sampler {
		"The profile has no threads; ask the user to try again with --force-java-sampler."
	} else {
		"The profile has no threads; ask the user to try again without --thread."
	};
	let focus = CLIENT_THREADS
		.iter()
		.chain(&["Server thread"])
		.find_map(|wanted| names.iter().position(|name| name == wanted))
		.or_else(|| {
			(0..threads.len())
				.max_by(|a, b| wall(&threads[*a]).total_cmp(&wall(&threads[*b])))
		})
		.ok_or(no_threads_advice)?;
	let thread = Thread::build(&threads[focus], &sources)?;
	let name = &names[focus];
	let client = CLIENT_THREADS.contains(&name.as_str());
	if client && !not_cpu {
		location(&mut out, &thread);
	}
	let _ = writeln!(
		out,
		"\n{name}: {:.1}s sampled. Percentages are of this thread's time.",
		thread.wall / 1000.0
	);
	rows(
		&mut out,
		"cost by mod (self time; gl-native = GL driver calls, jvm = Java runtime):",
		&thread,
		&thread.by_source(),
	);
	rows(&mut out, "top self time:", &thread, &thread.top_self());
	rows(
		&mut out,
		"top total time (inclusive, trunk frames over 90% left out):",
		&thread,
		&thread.top_total(),
	);
	if not_cpu {
		return Ok(out);
	}
	if client {
		client_sections(&mut out, &thread);
	}

	let hooks = thread.audit_hooks(1.0);
	let flagged: Vec<&HookRow> = hooks.iter().filter(|row| row.flagged).collect();
	let anomalies = thread.gl_anomalies();
	out.push_str("\nknown problems:\n");
	for row in &flagged {
		let _ = writeln!(
			out,
			"  PASS-THROUGH {} on {} ({:.2}%): {:.0}% of its time ran the original \
			 method, {:.0}% in its mod's code. Its fast path is probably turned off, \
			 often because another mod is loaded or a config toggle. Check the mod's \
			 source for isModLoaded / mixin plugin / config gates.",
			row.hook,
			row.on,
			row.pct,
			100.0 * row.through,
			100.0 * row.own
		);
	}
	for (call, caller, kind, pct) in &anomalies {
		let _ = writeln!(
			out,
			"  suspicious GL call {pct:.2}% {call} <- {caller} ({kind}): the GPU work \
			 around it is heavy"
		);
	}
	if flagged.is_empty() && anomalies.is_empty() {
		out.push_str("  none flagged\n");
	}
	if !hooks.is_empty() {
		out.push_str(
			"\nmixin hooks over 1% (pass = share in the original method, own = in the \
			 mod's code):\n",
		);
		for row in hooks.iter().take(10) {
			let _ = writeln!(
				out,
				"  {:6.2}%  pass {:3.0}%  own {:3.0}%  {} ({}){}",
				row.pct,
				100.0 * row.through,
				100.0 * row.own,
				row.hook,
				row.on,
				if row.flagged { "  PASS-THROUGH" } else { "" }
			);
		}
	}
	Ok(out)
}

fn profile_id(url: &str) -> Option<&str> {
	let url = url.trim();
	let rest = url
		.strip_prefix("https://")
		.or_else(|| url.strip_prefix("http://"))
		.unwrap_or(url);
	let rest = rest.split(['?', '#']).next()?.trim_end_matches('/');
	let id = match rest.split_once('/') {
		Some((
			"spark.lucko.me" | "spark-usercontent.lucko.me" | "bytebin.lucko.me",
			id,
		)) => id,
		Some(_) => return None,
		None => rest,
	};
	(!id.is_empty() && id.len() <= 40 && id.chars().all(|c| c.is_ascii_alphanumeric()))
		.then_some(id)
}

pub async fn read(http: &Client, url: &str) -> Result<String, String> {
	let id = profile_id(url)
		.ok_or("Give a spark link, such as https://spark.lucko.me/AbCd1234.")?;
	let response = http
		.get(format!("{USERCONTENT}{id}"))
		.header(header::USER_AGENT, USER_AGENT)
		.timeout(DOWNLOAD_LIMIT)
		.send()
		.await
		.map_err(|error| {
			format!("couldn't download the profile: {}", error.without_url())
		})?;
	if response.status() == StatusCode::NOT_FOUND {
		return Err(
			"That spark profile doesn't exist or has expired. Ask for a new one."
				.to_owned(),
		);
	}
	if !response.status().is_success() {
		return Err(format!("spark-usercontent answered {}", response.status()));
	}
	let kind = response
		.headers()
		.get(header::CONTENT_TYPE)
		.and_then(|value| value.to_str().ok())
		.and_then(|value| value.split(';').next())
		.unwrap_or_default()
		.trim()
		.to_owned();
	if kind != SAMPLER_TYPE {
		return Err(format!(
			"That link is {kind}, not a CPU profile (a heap dump or health report?). \
			 Ask for a /spark profiler link."
		));
	}
	let data = read_capped(response, MAX_BYTES).await?;
	read_bytes(id, data).await
}

/// A `.sparkprofile` file, which holds the same data as a spark link.
pub async fn read_file(http: &Client, id: &str, url: &str) -> Result<String, String> {
	read_bytes(id, download(http, url, MAX_BYTES).await?).await
}

async fn read_bytes(id: &str, data: Vec<u8>) -> Result<String, String> {
	let id = id.to_owned();
	spawn_blocking(move || decode(&id, data))
		.await
		.map_err(|_| BAD.to_owned())?
}

fn decode(id: &str, data: Vec<u8>) -> Result<String, String> {
	let data = if data.starts_with(&[0x1f, 0x8b]) {
		let mut out = Vec::new();
		GzDecoder::new(&data[..])
			.take(MAX_BYTES as u64 + 1)
			.read_to_end(&mut out)
			.map_err(|_| BAD)?;
		if out.len() > MAX_BYTES {
			return Err(TOO_BIG.to_owned());
		}
		out
	} else {
		data
	};
	if data.first() != Some(&0x0a) {
		return Err(BAD.to_owned());
	}
	report(id, &data)
}

#[cfg(test)]
mod tests {
	use std::{
		io::{Read, Write},
		net::TcpListener,
		thread,
	};

	use reqwest::Client;

	use super::{
		BAD, MAX_AUDITED_HOOKS, MAX_FIELDS, MAX_NODES, Msg, TOO_BIG, Thread, decode,
		integrated_gpu, is_library, jvm_flags, profile_id, read_file,
	};

	#[tokio::test]
	async fn an_attached_profile_reads_like_a_link() {
		let profile = include_bytes!("../tests/fixtures/sampleProf.bin");
		let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
		let url = format!("http://{}/a", listener.local_addr().expect("an address"));
		thread::spawn(move || {
			for body in [&profile[..], b"PK\x03\x04"] {
				let (mut socket, _) = listener.accept().expect("a request");
				let mut request = [0; 1024];
				let _ = socket.read(&mut request);
				let head = format!(
					"HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
					body.len()
				);
				let _ = socket.write_all(head.as_bytes());
				let _ = socket.write_all(body);
			}
		});
		let http = Client::new();
		assert_eq!(
			read_file(&http, "file", &url).await,
			decode("file", profile.to_vec())
		);
		assert_eq!(read_file(&http, "file", &url).await, Err(BAD.to_owned()));
	}

	#[test]
	fn links_are_checked() {
		assert_eq!(
			profile_id("https://spark.lucko.me/sampleProf"),
			Some("sampleProf")
		);
		assert_eq!(
			profile_id("spark-usercontent.lucko.me/sampleProf/"),
			Some("sampleProf")
		);
		assert_eq!(
			profile_id("bytebin.lucko.me/sampleProf/"),
			Some("sampleProf")
		);
		assert_eq!(profile_id("sampleProf"), Some("sampleProf"));
		assert_eq!(
			profile_id("https://spark.lucko.me/sampleProf?hl=1"),
			Some("sampleProf")
		);
		assert!(profile_id("https://evil.example/sampleProf").is_none());
		assert!(profile_id("https://spark.lucko.me/../x").is_none());
	}

	#[test]
	fn names_are_classified() {
		assert!(integrated_gpu("Intel(R) Core(TM) i7-1065G7 CPU @ 1.30GHz"));
		assert!(integrated_gpu("Apple M2 Pro"));
		assert!(!integrated_gpu("AMD Ryzen 7 5800X3D 8-Core Processor"));
		assert!(is_library("org_jetbrains_kotlin_kotlin-stdlib", false));
		assert!(!is_library("entity_model_features", true));
		assert!(is_library("fabric-api-base-v1", true));
		assert!(!is_library("sodium", false));
	}

	#[test]
	fn jvm_flags_keep_only_plain_values() {
		assert_eq!(
			jvm_flags(
				"-Xmx4G -Xss2m -XX:+UseG1GC -XX:MaxGCPauseMillis=50 \
				 -XX:OnError=mail_bob@example.com -Xlog:gc:file=gc.log \
				 -XX:HeapDumpPath=/home/bob -Dfoo=bar"
			),
			"-Xmx4G -Xss2m -XX:+UseG1GC -XX:MaxGCPauseMillis=50"
		);
	}

	#[test]
	fn jvm_flags_drop_word_values() {
		assert_eq!(
			jvm_flags(
				"-XX:OnError=kill -XX:HeapDumpPath=dump.hprof -XX:ErrorFile=crash \
				 -XX:MaxRAMPercentage=75.0 -XX:G1HeapRegionSize=32M -Xmxlots"
			),
			"-XX:MaxRAMPercentage=75.0 -XX:G1HeapRegionSize=32M"
		);
	}

	#[test]
	fn deep_chains_stay_linear() {
		let count = 200_000;
		let thread = Thread {
			wall: 1.0,
			total: vec![1.0; count],
			own: vec![0.0; count],
			kids: (0..count)
				.map(|at| {
					if at + 1 < count {
						vec![at + 1]
					} else {
						Vec::new()
					}
				})
				.collect(),
			parent: (0..count).map(|at| at.checked_sub(1)).collect(),
			class: vec!["a.B".to_owned(); count],
			method: vec!["run".to_owned(); count],
			source: vec!["mod".to_owned(); count],
			class_source: vec![None; count],
			hook: vec![None; count],
			hook_nested: vec![false; count],
		};
		assert_eq!(thread.top_total(), Vec::new());
		assert_eq!(
			thread.top_instances(|at| thread.method[at] == "run"),
			vec![0]
		);
	}

	#[test]
	fn distinct_nested_hooks_stay_bounded() {
		let count = 20_000;
		let thread = Thread {
			wall: 1.0,
			total: vec![1.0; count],
			own: vec![0.0; count],
			kids: (0..count)
				.map(|at| {
					if at + 1 < count {
						vec![at + 1]
					} else {
						Vec::new()
					}
				})
				.collect(),
			parent: (0..count).map(|at| at.checked_sub(1)).collect(),
			class: vec!["a.B".to_owned(); count],
			method: vec!["run".to_owned(); count],
			source: vec!["mod".to_owned(); count],
			class_source: vec![None; count],
			hook: (0..count)
				.map(|at| Some((format!("mod{at}"), "deferRender".to_owned())))
				.collect(),
			hook_nested: vec![false; count],
		};
		assert_eq!(thread.audit_hooks(1.0).len(), MAX_AUDITED_HOOKS);
	}

	#[test]
	fn oversized_profiles_are_refused() {
		let fields = [0x08, 0x00].repeat(MAX_FIELDS + 1);
		assert_eq!(Msg::parse(&fields).err().as_deref(), Some(TOO_BIG));
		let thread = [0x1a, 0x00].repeat(MAX_NODES + 1);
		let mut data = vec![0x0a, 0x00, 0x12];
		let mut len = thread.len();
		while len >= 0x80 {
			data.push(u8::try_from(len & 0x7f).unwrap() | 0x80);
			len >>= 7;
		}
		data.push(u8::try_from(len).unwrap());
		data.extend(thread);
		assert_eq!(decode("big", data).err().as_deref(), Some(TOO_BIG));
	}

	#[test]
	fn fixture_matches_the_reference_script() {
		let data = include_bytes!("../tests/fixtures/sampleProf.bin").to_vec();
		let out = decode("sampleProf", data).expect("the fixture decodes");
		for expected in [
			"spark profile sampleProf: Fabric 0.19.5, MC 26.2, client",
			"capture: 40s, java sampler every 4ms, tps 20.0, mspt 2.72 avg / 8 max, \
			 entities 11",
			"hint: java sampler in use; beware of safepoint bias",
			"CPU Intel Core i0-0000G0 (8 threads, process 26%)",
			"RAM 7.4/8.3 GB (90%)",
			"heap 0.8/1.4/3.2 GB",
			"-Xmx3072M",
			"hint: mobile-class CPU",
			"G1 Old Generation ran 4x since JVM start (avg 285 ms)",
			"mods: 435 loaded",
			"entity_model_features 3.3.12",
			"where: in a world",
			"Render thread: 19.9s sampled",
			" 48.59%  gl-native",
			" 16.92%  minecraft",
			"  2.05%  polydium",
			"  8.38%  GL32C.nglDrawElementsInstancedBaseVertex [gl-native]",
			"Minecraft.renderFrame 91.1",
			"LevelRenderer.render 37.3",
			"Sky 7.44%  gl-native 5.8  [minecraft 4.87, skyboxify 1.76",
			"PASS-THROUGH polydium$deferSky on LevelRenderer (7.44%)",
			"PASS-THROUGH polydium$skipPhaseWithoutGroups",
			"suspicious GL call 1.42% GL31C.glDrawArraysInstanced <- \
			 SkyRenderer.renderSkyDisc (small primitive)",
			" 37.34%  pass 100%  own  47%  iris$renderLevel (GameRenderer)\n",
		] {
			assert!(out.contains(expected), "missing {expected:?} in:\n{out}");
		}
		assert!(
			!out.contains("redacted") && !out.contains("Steve") && !out.contains("Users")
		);
	}
}
