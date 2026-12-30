use std::{
	ffi::OsString,
	fmt::Write,
	io::ErrorKind,
	path::{Path, PathBuf},
	process::{Output, Stdio},
	time::Duration,
};

use futures::future::join_all;
use reqwest::{Client, Url};
use serde_json::{Value, json};
use tokio::{
	io::{self, AsyncReadExt},
	process::Command,
	sync::Semaphore,
	time::timeout,
};
use uuid::Uuid;

use crate::{
	backend::{Backend, CallFailure, ToolError},
	mods::read_capped,
	render,
};

pub const TOOL: &str = "support_agent_attachment_media";
pub const MAX_IMAGES: usize = 8;
pub const MAX_VIDEOS: usize = 1;
const MAX_FRAMES: usize = 12;
const LONG_EDGE: u32 = 1568;
const FRAME_EDGE: u32 = 1024;
/// Base64 grows the bytes by a third, and the API takes at most 5 MB per image.
const IMAGE_BYTES: usize = 3_750_000;
const IMAGE_DOWNLOAD: usize = 20 * 1024 * 1024;
const VIDEO_DOWNLOAD: usize = 64 * 1024 * 1024;
const DOWNLOAD_LIMIT: Duration = Duration::from_secs(30);
const FFMPEG_LIMIT: Duration = Duration::from_secs(20);
/// A small file can declare a huge picture, which the decoder allocates in full
/// before the scale filter runs.
const MAX_PIXELS: &str = "50000000";
/// Each decode can hold a few hundred MB, and turns run side by side on a small host.
static FFMPEG_SLOTS: Semaphore = Semaphore::const_new(2);
const STDERR_CAP: u64 = 64 * 1024;
const IMAGE_TOKENS: u64 = 4_784;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
	Image,
	Video,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wanted {
	pub id: String,
	pub kind: Kind,
	pub name: String,
	pub message: String,
}

pub struct Image {
	label: String,
	media_type: &'static str,
	bytes: Vec<u8>,
	width: u32,
	height: u32,
}

#[derive(Default)]
pub struct Loaded {
	pub blocks: Vec<Value>,
	pub ids: Vec<String>,
}

fn kind(file: &Value) -> Option<Kind> {
	let content_type = render::text(file, "content_type");
	if content_type.starts_with("image/") {
		Some(Kind::Image)
	} else if content_type.starts_with("video/") {
		Some(Kind::Video)
	} else {
		None
	}
}

fn list<'a>(value: &'a Value, key: &str) -> &'a [Value] {
	value
		.get(key)
		.and_then(Value::as_array)
		.map_or(&[], Vec::as_slice)
}

/// The player's images and videos the model should look at this turn: what came
/// after the last agent or staff message, then anything not shown before.
/// Newest win the caps. Comes back oldest first.
pub fn wanted(ticket: &Value, seen: impl Fn(&str) -> bool) -> Vec<Wanted> {
	let messages = list(ticket, "messages");
	let author = |message: &Value| render::text(message, "author_kind");
	let fresh_from = messages
		.iter()
		.rposition(|message| matches!(author(message).as_str(), "agent" | "staff"))
		.map_or(0, |at| at + 1);
	let mut sent: Vec<(String, String, bool)> = Vec::new();
	for (at, message) in messages.iter().enumerate().rev() {
		if author(message) != "contact" {
			continue;
		}
		for id in list(message, "attachment_ids")
			.iter()
			.rev()
			.filter_map(Value::as_str)
		{
			sent.push((id.to_owned(), render::text(message, "id"), at >= fresh_from));
		}
	}
	let (mut images, mut videos) = (0, 0);
	let mut picked = Vec::new();
	for (id, message, fresh) in sent {
		let Some(file) = list(ticket, "attachments")
			.iter()
			.find(|file| render::text(file, "id") == id)
		else {
			continue;
		};
		let Some(kind) = kind(file) else {
			continue;
		};
		if file.get("gone").and_then(Value::as_bool) == Some(true)
			|| (!fresh && seen(&id))
		{
			continue;
		}
		let (count, cap) = match kind {
			Kind::Image => (&mut images, MAX_IMAGES),
			Kind::Video => (&mut videos, MAX_VIDEOS),
		};
		if *count >= cap {
			continue;
		}
		*count += 1;
		picked.push(Wanted {
			id,
			kind,
			name: render::text(file, "file_name"),
			message,
		});
	}
	picked.reverse();
	picked
}

/// The media type and size, read from the bytes rather than trusting the
/// upload's content type.
pub fn image_info(bytes: &[u8]) -> Option<(&'static str, u32, u32)> {
	let get = |at: usize, len: usize| bytes.get(at..at + len);
	let be16 = |at| get(at, 2).map(|b| u32::from(u16::from_be_bytes([b[0], b[1]])));
	let be32 = |at| get(at, 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
	let le16 = |at| get(at, 2).map(|b| u32::from(u16::from_le_bytes([b[0], b[1]])));
	let le24 = |at| get(at, 3).map(|b| u32::from_le_bytes([b[0], b[1], b[2], 0]));
	let le32 = |at| get(at, 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
	if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
		return Some(("image/png", be32(16)?, be32(20)?));
	}
	if bytes.starts_with(b"GIF8") {
		return Some(("image/gif", le16(6)?, le16(8)?));
	}
	if bytes.starts_with(b"RIFF") && get(8, 4) == Some(b"WEBP") {
		let (width, height) = match get(12, 4)? {
			b"VP8 " => (le16(26)? & 0x3fff, le16(28)? & 0x3fff),
			b"VP8L" => {
				let packed = le32(21)?;
				((packed & 0x3fff) + 1, ((packed >> 14) & 0x3fff) + 1)
			}
			b"VP8X" => (le24(24)? + 1, le24(27)? + 1),
			_ => return None,
		};
		return Some(("image/webp", width, height));
	}
	if bytes.starts_with(&[0xff, 0xd8]) {
		let mut at = 2;
		while at + 9 <= bytes.len() {
			if bytes[at] != 0xff {
				return None;
			}
			let marker = bytes[at + 1];
			if marker == 0xff {
				at += 1;
				continue;
			}
			if (0xc0..=0xcf).contains(&marker) && !matches!(marker, 0xc4 | 0xc8 | 0xcc) {
				return Some(("image/jpeg", be16(at + 7)?, be16(at + 5)?));
			}
			at += 2 + be16(at + 2)? as usize;
		}
	}
	None
}

fn demuxer(media_type: &str) -> &'static str {
	match media_type {
		"image/png" => "png_pipe",
		"image/gif" => "gif",
		"image/webp" => "webp_pipe",
		_ => "jpeg_pipe",
	}
}

fn video_demuxer(bytes: &[u8]) -> Option<&'static str> {
	if bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
		Some("matroska")
	} else if matches!(
		bytes.get(4..8),
		Some(b"ftyp" | b"moov" | b"mdat" | b"wide" | b"free")
	) {
		Some("mov")
	} else {
		None
	}
}

fn image_tokens(width: u32, height: u32) -> u64 {
	(u64::from(width.div_ceil(28)) * u64::from(height.div_ceil(28))).min(IMAGE_TOKENS)
}

fn base64(bytes: &[u8]) -> String {
	const TABLE: &[u8; 64] =
		b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
	let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
	for chunk in bytes.chunks(3) {
		let packed = chunk.iter().enumerate().fold(0u32, |packed, (at, byte)| {
			packed | u32::from(*byte) << (16 - 8 * at)
		});
		for at in 0..4 {
			if at <= chunk.len() {
				out.push(char::from(TABLE[(packed >> (18 - 6 * at)) as usize & 63]));
			} else {
				out.push('=');
			}
		}
	}
	out
}

pub fn image_block(media_type: &str, bytes: &[u8]) -> Value {
	json!({
		"type": "image",
		"source": { "type": "base64", "media_type": media_type, "data": base64(bytes) }
	})
}

/// About one frame a second, at most `MAX_FRAMES`, each in the middle of its
/// slice of the clip. Without a known length, the first seconds; the ones past
/// the end come back empty.
#[allow(
	clippy::cast_precision_loss,
	clippy::cast_possible_truncation,
	clippy::cast_sign_loss
)]
pub fn frame_times(duration: Option<f64>) -> Vec<f64> {
	let Some(duration) =
		duration.filter(|duration| duration.is_finite() && *duration > 0.0)
	else {
		return (0..MAX_FRAMES).map(|at| at as f64 + 0.5).collect();
	};
	let count = (duration.ceil() as usize).clamp(1, MAX_FRAMES);
	(0..count)
		.map(|at| duration * (at as f64 + 0.5) / count as f64)
		.collect()
}

fn duration(stderr: &str) -> Option<f64> {
	let raw = stderr.split("Duration: ").nth(1)?.split(',').next()?.trim();
	let mut parts = raw.split(':').map(str::parse::<f64>);
	let (hours, minutes, seconds) = (
		parts.next()?.ok()?,
		parts.next()?.ok()?,
		parts.next()?.ok()?,
	);
	Some(hours * 3600.0 + minutes * 60.0 + seconds)
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn stamp(seconds: f64) -> String {
	let tenths = (seconds * 10.0).round() as u64;
	format!("{}:{:02}.{}", tenths / 600, tenths / 10 % 60, tenths % 10)
}

struct TempDir(PathBuf);

impl TempDir {
	fn new() -> Option<Self> {
		let path =
			std::env::temp_dir().join(format!("support-agent-media-{}", Uuid::now_v7()));
		std::fs::create_dir(&path).ok()?;
		Some(Self(path))
	}
}

impl Drop for TempDir {
	fn drop(&mut self) {
		if let Err(error) = std::fs::remove_dir_all(&self.0) {
			tracing::warn!(dir = %self.0.display(), %error, "couldn't remove a media folder");
		}
	}
}

/// Untrusted input, so the demuxer is forced and only local files may be
/// opened: a playlist posing as a video can't pull in other files or URLs.
async fn ffmpeg(
	dir: &Path,
	format: &str,
	input: &Path,
	before: &[OsString],
	after: &[OsString],
) -> Option<Output> {
	let _slot = FFMPEG_SLOTS.acquire().await.ok()?;
	let mut command = Command::new("ffmpeg");
	command
		.args([
			"-hide_banner",
			"-nostdin",
			"-protocol_whitelist",
			"file",
			"-max_pixels",
			MAX_PIXELS,
			"-f",
			format,
		])
		.args(before)
		.arg("-i")
		.arg(input)
		.args(after)
		.current_dir(dir)
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::piped())
		.kill_on_drop(true);
	let mut child = match command.spawn() {
		Ok(child) => child,
		Err(error) if error.kind() == ErrorKind::NotFound => {
			tracing::info!(
				"ffmpeg isn't on PATH, skipping the player's media that needs it"
			);
			return None;
		}
		Err(error) => {
			tracing::info!(%error, "couldn't run ffmpeg");
			return None;
		}
	};
	let run = async {
		let mut stderr = Vec::new();
		if let Some(pipe) = child.stderr.take() {
			let mut pipe = pipe.take(STDERR_CAP);
			let _ = pipe.read_to_end(&mut stderr).await;
			let _ = io::copy(&mut pipe.into_inner(), &mut io::sink()).await;
		}
		child.wait().await.map(|status| Output {
			status,
			stdout: Vec::new(),
			stderr,
		})
	};
	match timeout(FFMPEG_LIMIT, run).await {
		Ok(Ok(output)) => Some(output),
		Ok(Err(error)) => {
			tracing::info!(%error, "couldn't run ffmpeg");
			None
		}
		Err(_) => {
			tracing::info!("ffmpeg took too long");
			None
		}
	}
}

fn scale(edge: u32) -> String {
	format!(
		"scale='min({edge},iw)':'min({edge},ih)':force_original_aspect_ratio=decrease"
	)
}

async fn render_frame(
	dir: &Path,
	format: &str,
	input: &Path,
	at: Option<f64>,
	edge: u32,
) -> Option<Image> {
	let output = dir.join("frame.jpg");
	let before: Vec<OsString> = at
		.map(|at| vec!["-ss".into(), format!("{at:.3}").into()])
		.unwrap_or_default();
	let filter = scale(edge);
	let mut after: Vec<OsString> =
		["-frames:v", "1", "-vf", filter.as_str(), "-q:v", "4", "-y"]
			.map(OsString::from)
			.to_vec();
	after.push(output.clone().into());
	if !ffmpeg(dir, format, input, &before, &after)
		.await?
		.status
		.success()
	{
		return None;
	}
	let bytes = std::fs::read(&output).ok()?;
	let _ = std::fs::remove_file(&output);
	let (media_type, width, height) = image_info(&bytes)?;
	(bytes.len() <= IMAGE_BYTES).then(|| Image {
		label: at.map(stamp).unwrap_or_default(),
		media_type,
		bytes,
		width,
		height,
	})
}

async fn fit_image(bytes: Vec<u8>) -> Option<Image> {
	// Always re-encoded, so the API only gets images ffmpeg could decode.
	let (media_type, ..) = image_info(&bytes)?;
	let dir = TempDir::new()?;
	let input = dir.0.join("input");
	std::fs::write(&input, &bytes).ok()?;
	render_frame(&dir.0, demuxer(media_type), &input, None, LONG_EDGE).await
}

async fn video_frames(bytes: &[u8]) -> Vec<Image> {
	let Some(format) = video_demuxer(bytes) else {
		return Vec::new();
	};
	let Some(dir) = TempDir::new() else {
		return Vec::new();
	};
	let input = dir.0.join("input");
	if std::fs::write(&input, bytes).is_err() {
		return Vec::new();
	}
	let Some(probe) = ffmpeg(&dir.0, format, &input, &[], &[]).await else {
		return Vec::new();
	};
	let length = duration(&String::from_utf8_lossy(&probe.stderr));
	let mut frames = Vec::new();
	for at in frame_times(length) {
		if let Some(frame) =
			render_frame(&dir.0, format, &input, Some(at), FRAME_EDGE).await
		{
			frames.push(frame);
		}
	}
	frames
}

pub async fn download(http: &Client, url: &str, cap: usize) -> Result<Vec<u8>, String> {
	let url = Url::parse(url).map_err(|_| "the media link isn't a URL".to_owned())?;
	let host = url.host_str().map(str::to_owned);
	let response = http
		.get(url)
		.timeout(DOWNLOAD_LIMIT)
		.send()
		.await
		.map_err(|error| format!("the download failed: {}", error.without_url()))?;
	if response.url().host_str().map(str::to_owned) != host {
		return Err("the media link redirected to another host".to_owned());
	}
	if !response.status().is_success() {
		return Err(format!("storage answered {}", response.status()));
	}
	read_capped(response, cap).await
}

async fn load(
	backend: &Backend,
	http: &Client,
	turn_id: Uuid,
	file: &Wanted,
) -> Result<Vec<Image>, CallFailure> {
	let found = backend
		.call(TOOL, json!({ "id": file.id, "turn_id": turn_id }))
		.await?;
	let cap = match file.kind {
		Kind::Image => IMAGE_DOWNLOAD,
		Kind::Video => VIDEO_DOWNLOAD,
	};
	let bytes = match download(http, &render::text(&found, "url"), cap).await {
		Ok(bytes) => bytes,
		Err(error) => {
			tracing::info!(attachment = %file.id, %error, "skipping the player's media");
			return Ok(Vec::new());
		}
	};
	Ok(match file.kind {
		Kind::Image => fit_image(bytes).await.into_iter().collect(),
		Kind::Video => video_frames(&bytes).await,
	})
}

fn blocks(file: &Wanted, images: &[Image]) -> Vec<Value> {
	let name = render::slot("ticket", &file.name);
	let mut label = match file.kind {
		Kind::Image => format!("The player's image {name} (file {}", file.id),
		Kind::Video => format!(
			"Frames from the player's video {name}, each after its time in the clip \
			 (file {}",
			file.id
		),
	};
	if !file.message.is_empty() {
		let _ = write!(label, ", sent with message {}", file.message);
	}
	label.push_str("):");
	let mut out = vec![json!({ "type": "text", "text": label })];
	for image in images {
		if !image.label.is_empty() {
			out.push(json!({ "type": "text", "text": format!("At {}:", image.label) }));
		}
		out.push(image_block(image.media_type, &image.bytes));
	}
	out
}

/// Keeps the newest files whose images fit in `allowance` tokens.
fn within(loaded: Vec<(Wanted, Vec<Image>)>, allowance: u64) -> Loaded {
	let mut kept = Vec::new();
	let mut tokens = 0;
	for (file, images) in loaded.into_iter().rev() {
		let cost: u64 = images
			.iter()
			.map(|image| image_tokens(image.width, image.height))
			.sum();
		if images.is_empty() || tokens + cost > allowance {
			continue;
		}
		tokens += cost;
		kept.push((file, images));
	}
	kept.reverse();
	Loaded {
		blocks: kept
			.iter()
			.flat_map(|(file, images)| blocks(file, images))
			.collect(),
		ids: kept.into_iter().map(|(file, _)| file.id).collect(),
	}
}

/// Image blocks for `wanted`, at most `allowance` tokens of them. A backend
/// error for which `stops` holds comes back so the turn can end; others skip
/// the file.
pub async fn read(
	backend: &Backend,
	http: &Client,
	turn_id: Uuid,
	wanted: Vec<Wanted>,
	allowance: u64,
	stops: fn(&ToolError) -> bool,
) -> Result<Loaded, ToolError> {
	if wanted.is_empty() || allowance == 0 || !backend.has_tool(TOOL).await {
		return Ok(Loaded::default());
	}
	let results =
		join_all(wanted.iter().map(|file| load(backend, http, turn_id, file))).await;
	let mut loaded = Vec::new();
	for (file, result) in wanted.into_iter().zip(results) {
		match result {
			Ok(images) => loaded.push((file, images)),
			Err(CallFailure::Tool(error)) if stops(&error) => return Err(error),
			Err(error) => {
				tracing::info!(attachment = %file.id, %error, "skipping the player's media");
			}
		}
	}
	Ok(within(loaded, allowance))
}

#[cfg(test)]
mod tests {
	use std::{
		collections::HashSet,
		io::Write,
		sync::{Arc, Mutex},
	};

	use flate2::{Compression, write::ZlibEncoder};
	use reqwest::Client;
	use serde_json::{Value, json};
	use uuid::Uuid;

	use super::{
		Image, Kind, MAX_FRAMES, MAX_IMAGES, TOOL, Wanted, base64, duration, fit_image,
		frame_times, image_block, image_info, read, stamp, wanted, within,
	};
	use crate::backend::{Backend, CallFailure, Stub, ToolError};

	fn png(width: u32, height: u32) -> Vec<u8> {
		let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
		bytes.extend(width.to_be_bytes());
		bytes.extend(height.to_be_bytes());
		bytes
	}

	#[test]
	fn an_image_block_carries_base64_of_the_bytes() {
		assert_eq!(base64(b"Man"), "TWFu");
		assert_eq!(base64(b"Ma"), "TWE=");
		assert_eq!(base64(b"M"), "TQ==");
		assert_eq!(base64(&[0xff, 0xfe, 0xfd, 0x00]), "//79AA==");
		let bytes = png(640, 480);
		let (media_type, width, height) = image_info(&bytes).unwrap();
		assert_eq!((media_type, width, height), ("image/png", 640, 480));
		assert_eq!(
			image_block(media_type, b"Man"),
			json!({
				"type": "image",
				"source": { "type": "base64", "media_type": "image/png", "data": "TWFu" }
			})
		);
	}

	#[test]
	fn image_sizes_come_from_the_bytes() {
		let mut jpeg = vec![0xff, 0xd8, 0xff, 0xe0, 0, 4, 0, 0];
		jpeg.extend([0xff, 0xc0, 0, 17, 8, 0x02, 0xd0, 0x05, 0x00, 3]);
		assert_eq!(image_info(&jpeg), Some(("image/jpeg", 1280, 720)));
		let mut gif = b"GIF89a".to_vec();
		gif.extend([0x20, 0x03, 0x58, 0x02]);
		assert_eq!(image_info(&gif), Some(("image/gif", 800, 600)));
		let mut webp = b"RIFF\0\0\0\0WEBPVP8X".to_vec();
		webp.extend([0; 8]);
		webp.extend([0xff, 0x0f, 0, 0x37, 0x08, 0]);
		assert_eq!(image_info(&webp), Some(("image/webp", 4096, 2104)));
		assert_eq!(image_info(b"not an image at all"), None);
	}

	#[test]
	fn short_clips_get_a_frame_a_second() {
		assert_eq!(frame_times(Some(3.0)), [0.5, 1.5, 2.5]);
		assert_eq!(frame_times(Some(0.4)), [0.2]);
		assert_eq!(frame_times(None).len(), MAX_FRAMES);
		assert_eq!(frame_times(Some(f64::NAN)).len(), MAX_FRAMES);
	}

	#[test]
	fn long_clips_spread_twelve_frames() {
		let times = frame_times(Some(120.0));
		assert_eq!(times.len(), MAX_FRAMES);
		assert!((times[0] - 5.0).abs() < 1e-9);
		assert!((times[11] - 115.0).abs() < 1e-9);
		assert_eq!(stamp(times[11]), "1:55.0");
		let probe = "  Duration: 00:02:03.45, start: 0.000000, bitrate: 1000 kb/s";
		assert!((duration(probe).unwrap() - 123.45).abs() < 1e-9);
		assert_eq!(duration("  Duration: N/A, bitrate: N/A"), None);
	}

	fn ticket(images: usize) -> Value {
		let ids: Vec<String> = (0..images).map(|at| format!("i{at}")).collect();
		let mut files: Vec<Value> = ids
			.iter()
			.map(|id| json!({ "id": id, "kind": "image", "content_type": "image/png", "file_name": "a.png" }))
			.collect();
		files.push(
			json!({ "id": "v1", "content_type": "video/mp4", "file_name": "a.mp4" }),
		);
		files.push(
			json!({ "id": "v2", "content_type": "video/mp4", "file_name": "b.mp4" }),
		);
		files.push(json!({ "id": "log", "kind": "log", "content_type": "text/plain" }));
		files.push(json!({ "id": "gone", "content_type": "image/png", "gone": true }));
		json!({
			"attachments": files,
			"messages": [
				{ "id": "m1", "author_kind": "contact", "attachment_ids": ["old", "v1"] },
				{ "id": "m2", "author_kind": "agent" },
				{ "id": "m3", "author_kind": "contact", "attachment_ids": ids },
				{ "id": "m4", "author_kind": "contact", "attachment_ids": ["v2", "log", "gone"] }
			]
		})
	}

	#[test]
	fn the_caps_keep_the_newest_media() {
		let picked = wanted(&ticket(10), |_| false);
		let ids: Vec<&str> = picked.iter().map(|file| file.id.as_str()).collect();
		assert_eq!(ids, ["i2", "i3", "i4", "i5", "i6", "i7", "i8", "i9", "v2"]);
		assert_eq!(
			picked
				.iter()
				.filter(|file| file.kind == Kind::Image)
				.count(),
			MAX_IMAGES
		);
		assert_eq!(picked[0].message, "m3");
	}

	#[test]
	fn seen_media_comes_back_only_when_it_is_new() {
		let picked = wanted(&ticket(1), |id| id != "i0");
		let ids: Vec<&str> = picked.iter().map(|file| file.id.as_str()).collect();
		assert_eq!(ids, ["i0", "v2"]);
		let picked = wanted(&ticket(0), |_| false);
		let ids: Vec<&str> = picked.iter().map(|file| file.id.as_str()).collect();
		assert_eq!(ids, ["v2"], "one video at most, the newest");
		let ticket = json!({
			"attachments": [{ "id": "a", "content_type": "image/png" }],
			"messages": [
				{ "id": "m1", "author_kind": "contact", "attachment_ids": ["a"] },
				{ "id": "m2", "author_kind": "staff" }
			]
		});
		assert_eq!(wanted(&ticket, |_| false).len(), 1);
		assert!(wanted(&ticket, |_| true).is_empty());
	}

	#[test]
	fn media_past_the_token_allowance_is_left_out() {
		let file = |id: &str| Wanted {
			id: id.to_owned(),
			kind: Kind::Image,
			name: "a.png".to_owned(),
			message: "m1".to_owned(),
		};
		let image = || Image {
			label: String::new(),
			media_type: "image/png",
			bytes: png(1400, 1400),
			width: 1400,
			height: 1400,
		};
		let loaded = within(
			vec![(file("old"), vec![image()]), (file("new"), vec![image()])],
			3_000,
		);
		assert_eq!(loaded.ids, ["new"]);
		assert_eq!(loaded.blocks.len(), 2);
		assert_eq!(loaded.blocks[1]["type"], "image");
	}

	fn real_png(width: u32, height: u32) -> Vec<u8> {
		let chunk = |out: &mut Vec<u8>, kind: &[u8], data: &[u8]| {
			let mut crc = flate2::Crc::new();
			crc.update(kind);
			crc.update(data);
			out.extend(u32::try_from(data.len()).unwrap().to_be_bytes());
			out.extend(kind);
			out.extend(data);
			out.extend(crc.sum().to_be_bytes());
		};
		let row = vec![0; width.div_ceil(8) as usize + 1];
		let mut zlib = ZlibEncoder::new(Vec::new(), Compression::fast());
		for _ in 0..height {
			zlib.write_all(&row).unwrap();
		}
		let mut header = width.to_be_bytes().to_vec();
		header.extend(height.to_be_bytes());
		header.extend([1, 0, 0, 0, 0]);
		let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
		chunk(&mut out, b"IHDR", &header);
		chunk(&mut out, b"IDAT", &zlib.finish().unwrap());
		chunk(&mut out, b"IEND", &[]);
		out
	}

	fn has_ffmpeg() -> bool {
		std::process::Command::new("ffmpeg")
			.arg("-version")
			.output()
			.is_ok()
	}

	#[tokio::test]
	async fn only_images_ffmpeg_could_read_are_sent() {
		if !has_ffmpeg() {
			return;
		}
		let image = fit_image(real_png(64, 48)).await.unwrap();
		assert_eq!(
			(image.media_type, image.width, image.height),
			("image/jpeg", 64, 48)
		);
		assert!(fit_image(png(64, 48)).await.is_none(), "a corrupt image");
	}

	#[tokio::test]
	async fn huge_images_are_refused_before_decoding() {
		if !has_ffmpeg() {
			return;
		}
		assert!(fit_image(real_png(8000, 8000)).await.is_none());
	}

	struct NoMedia {
		tools: HashSet<String>,
		calls: Mutex<Vec<String>>,
	}

	impl Stub for NoMedia {
		fn tools(&self) -> &HashSet<String> {
			&self.tools
		}

		fn call(&self, name: &str, _: Value) -> Result<Value, CallFailure> {
			self.calls.lock().unwrap().push(name.to_owned());
			Err(CallFailure::Tool(ToolError {
				status: 404,
				code: "not_found".to_owned(),
				retry_after: None,
				text: String::new(),
			}))
		}
	}

	#[tokio::test]
	async fn nothing_is_fetched_without_the_tool() {
		let _ = rustls::crypto::ring::default_provider().install_default();
		let wanted = wanted(&ticket(2), |_| false);
		for tools in [HashSet::new(), HashSet::from([TOOL.to_owned()])] {
			let stub = Arc::new(NoMedia {
				tools,
				calls: Mutex::new(Vec::new()),
			});
			let backend = Backend::stubbed(Client::new(), stub.clone());
			let loaded = read(
				&backend,
				&Client::new(),
				Uuid::nil(),
				wanted.clone(),
				20_000,
				|_| false,
			)
			.await
			.unwrap();
			assert!(loaded.blocks.is_empty());
			let offered = stub.tools.contains(TOOL);
			assert_eq!(
				stub.calls.lock().unwrap().len(),
				if offered { 3 } else { 0 }
			);
		}
	}
}
