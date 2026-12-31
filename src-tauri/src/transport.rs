// SPDX-License-Identifier: Apache-2.0

//! The shell's HTTP transport, and the session it carries.
//!
//! The bundled web app does not hold the session. Its API calls and uploads arrive here as
//! plain request descriptions — the shape `NativeRuntime.fetch` defines in
//! `@anthers/web-shared`'s `rpc.ts` — and this module performs them in Rust, using the
//! reqwest client `tauri-plugin-http` already provides.
//!
//! The bearer is attached here and nowhere else. It is read from the shell's native session
//! (`session.rs`, backed by the Android keystore), only for a request marked
//! `auth: "session"`, and only when the request's origin is the API origin. A request asking
//! for the session on any other origin is refused rather than sent: silently dropping the
//! header would let the web client believe an authenticated call happened, and silently
//! sending it would hand the credential to a host with no business seeing it.
//!
//! Request bodies cross the IPC boundary base64-encoded (Tauri's Android IPC is JSON-only),
//! are decoded here, and are written out through a chunked body so progress is reported in
//! bytes as they leave the client. A multipart form is encoded here, with a fresh boundary
//! chosen by the shell. An abort cancels the in-flight request through `cancel_native_fetch`.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Mutex;
use std::task::{Context, Poll};

use base64::Engine as _;
use bytes::Bytes;
use http_body::{Body as HttpBody, Frame, SizeHint};
use serde::{Deserialize, Serialize};
use tauri::ipc::{Channel, JavaScriptChannelId};
use tauri::State;
use tauri_plugin_http::reqwest;
use tauri_plugin_http::reqwest::header::{HeaderName, HeaderValue};
use tauri_plugin_http::reqwest::Url;
use tokio::sync::oneshot;

use crate::session::Session;

/// How much of an upload body leaves the client at a time, and therefore how often progress
/// is reported. Large enough that the per-message cost is negligible, small enough that a
/// progress bar moves during a large file.
const UPLOAD_CHUNK: usize = 64 * 1024;

/// The error a canceled request resolves with. The web wrapper turns an abort into an
/// `AbortError` on its own; this is only the command's answer for the abandoned invocation.
const CANCELED: &str = "The request was canceled.";

/// Whether a request is allowed to carry the shell's session bearer.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AuthMode {
	/// Attach `Authorization: Bearer <token>` if the target origin is the API origin.
	Session,
	/// Anonymous: never attach the bearer.
	None,
}

/// One part of a multipart form the web client asked the shell to encode.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum FormEntry {
	Field {
		name: String,
		value: String,
	},
	File {
		name: String,
		filename: String,
		#[serde(rename = "contentType")]
		content_type: String,
		/// The file's bytes, base64-encoded for the JSON IPC boundary.
		base64: String,
	},
}

/// A request body, in the wire shape the injected wrapper produces from the platform's
/// `NativeTransportBody`.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum FetchBody {
	Text { text: String },
	Bytes { base64: String },
	Form { entries: Vec<FormEntry> },
}

/// Everything one `native_fetch` invocation carries.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FetchRequest {
	/// The web wrapper's id for this request, used to cancel it.
	pub id: String,
	pub method: String,
	pub url: String,
	#[serde(default)]
	pub headers: BTreeMap<String, String>,
	pub auth: AuthMode,
	#[serde(default)]
	pub body: Option<FetchBody>,
}

/// One HTTP answer, whatever its status. `body` is the complete response body,
/// base64-encoded for the JSON IPC boundary.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FetchResponse {
	pub status: u16,
	pub status_text: String,
	pub headers: BTreeMap<String, String>,
	pub body: String,
}

/// Upload progress in bytes, sent over the command's channel.
#[derive(Clone, Copy, Serialize)]
pub struct UploadProgress {
	loaded: u64,
	total: Option<u64>,
}

/// The request body plan: what content-type to set, the chunks to write, and their length.
struct BodyPlan {
	content_type: Option<String>,
	chunks: Vec<Bytes>,
	total: u64,
}

/// The shell's HTTP client and the requests currently in flight.
pub struct Transport {
	client: reqwest::Client,
	pending: Mutex<Pending>,
}

#[derive(Default)]
struct Pending {
	waiting: HashMap<String, oneshot::Sender<()>>,
	/// Ids canceled before their request registered — the two commands can cross in the
	/// IPC channel. Consumed by the next registration of that id.
	canceled: HashSet<String>,
}

impl Transport {
	pub fn new() -> Self {
		Self {
			client: reqwest::Client::new(),
			pending: Mutex::new(Pending::default()),
		}
	}

	fn register(&self, id: &str) -> Result<oneshot::Receiver<()>, String> {
		let mut pending = self
			.pending
			.lock()
			.map_err(|_| "The transport is unavailable.".to_string())?;
		if pending.canceled.remove(id) {
			return Err(CANCELED.to_string());
		}
		let (sender, receiver) = oneshot::channel();
		pending.waiting.insert(id.to_string(), sender);
		Ok(receiver)
	}

	fn cancel(&self, id: &str) {
		let Ok(mut pending) = self.pending.lock() else {
			return;
		};
		if let Some(sender) = pending.waiting.remove(id) {
			let _ = sender.send(());
		} else {
			pending.canceled.insert(id.to_string());
		}
	}

	fn finish(&self, id: &str) {
		if let Ok(mut pending) = self.pending.lock() {
			pending.waiting.remove(id);
			pending.canceled.remove(id);
		}
	}
}

impl Default for Transport {
	fn default() -> Self {
		Self::new()
	}
}

/// Keeps a request's cancellation slot alive for exactly as long as the request runs.
struct InFlight<'a> {
	transport: &'a Transport,
	id: &'a str,
}

impl Drop for InFlight<'_> {
	fn drop(&mut self) {
		self.transport.finish(self.id);
	}
}

/// A request body streamed in [`UPLOAD_CHUNK`] pieces, reporting progress as each leaves.
struct ChunkedBody {
	chunks: VecDeque<Bytes>,
	remaining: u64,
	total: u64,
	loaded: u64,
	progress: Option<Channel<UploadProgress>>,
}

impl ChunkedBody {
	fn new(chunks: Vec<Bytes>, total: u64, progress: Option<Channel<UploadProgress>>) -> Self {
		Self {
			chunks: chunks
				.into_iter()
				.filter(|chunk| !chunk.is_empty())
				.collect(),
			remaining: total,
			total,
			loaded: 0,
			progress,
		}
	}
}

impl HttpBody for ChunkedBody {
	type Data = Bytes;
	type Error = Infallible;

	fn poll_frame(
		mut self: Pin<&mut Self>,
		_cx: &mut Context<'_>,
	) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
		let this = self.as_mut().get_mut();
		let Some(mut next) = this.chunks.pop_front() else {
			return Poll::Ready(None);
		};
		let data = if next.len() > UPLOAD_CHUNK {
			let head = next.split_to(UPLOAD_CHUNK);
			this.chunks.push_front(next);
			head
		} else {
			next
		};
		this.loaded += data.len() as u64;
		this.remaining -= data.len() as u64;
		if let Some(progress) = &this.progress {
			let _ = progress.send(UploadProgress {
				loaded: this.loaded,
				total: Some(this.total),
			});
		}
		Poll::Ready(Some(Ok(Frame::data(data))))
	}

	fn is_end_stream(&self) -> bool {
		self.remaining == 0
	}

	fn size_hint(&self) -> SizeHint {
		SizeHint::with_exact(self.remaining)
	}
}

/// Whether a request may carry the session bearer, refusing the case that must not be
/// resolved silently.
fn session_allowed(auth: AuthMode, target: &Url, api_base: &str) -> Result<bool, String> {
	if auth == AuthMode::None {
		return Ok(false);
	}
	let base = Url::parse(api_base)
		.map_err(|_| "The app's API address is not a valid URL.".to_string())?;
	if target.origin() != base.origin() {
		return Err(
			"Refusing to send the session to an address outside the Anthers API.".to_string(),
		);
	}
	Ok(true)
}

/// Build the `Authorization` value for an allowed request, or `None`.
fn bearer_header(allow: bool, token: Option<&str>) -> Option<String> {
	if !allow {
		return None;
	}
	token
		.filter(|token| !token.is_empty())
		.map(|token| format!("Bearer {token}"))
}

/// Choose a fresh multipart boundary.
fn new_boundary() -> String {
	let mut bytes = [0u8; 16];
	getrandom::getrandom(&mut bytes).expect("the OS has no randomness");
	let suffix: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
	format!("----anthers-mobile-{suffix}")
}

/// Escape a form parameter value so it cannot break the header.
fn escape_param(value: &str) -> String {
	let mut escaped = String::with_capacity(value.len());
	for character in value.chars() {
		match character {
			'"' => escaped.push_str("%22"),
			'\r' => escaped.push_str("%0D"),
			'\n' => escaped.push_str("%0A"),
			_ => escaped.push(character),
		}
	}
	escaped
}

/// Plan a request body: its content-type (when the shell owns it), its chunks, its length.
fn plan_body(body: FetchBody, boundary: &str) -> Result<BodyPlan, String> {
	match body {
		FetchBody::Text { text } => {
			let bytes = Bytes::from(text.into_bytes());
			let total = bytes.len() as u64;
			Ok(BodyPlan {
				content_type: None,
				chunks: vec![bytes],
				total,
			})
		}
		FetchBody::Bytes { base64 } => {
			let bytes = base64::engine::general_purpose::STANDARD
				.decode(base64.as_bytes())
				.map_err(|_| "The request body could not be read.".to_string())?;
			let bytes = Bytes::from(bytes);
			let total = bytes.len() as u64;
			Ok(BodyPlan {
				content_type: None,
				chunks: vec![bytes],
				total,
			})
		}
		FetchBody::Form { entries } => {
			let mut chunks = Vec::new();
			for entry in entries {
				match entry {
					FormEntry::Field { name, value } => {
						chunks.push(Bytes::from(format!(
							"--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"\r\n\r\n{value}\r\n",
							escape_param(&name)
						)));
					}
					FormEntry::File {
						name,
						filename,
						content_type,
						base64,
					} => {
						let bytes = base64::engine::general_purpose::STANDARD
							.decode(base64.as_bytes())
							.map_err(|_| "The uploaded file could not be read.".to_string())?;
						chunks.push(Bytes::from(format!(
							"--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\nContent-Type: {content_type}\r\n\r\n",
							escape_param(&name),
							escape_param(&filename)
						)));
						chunks.push(Bytes::from(bytes));
						chunks.push(Bytes::from_static(b"\r\n"));
					}
				}
			}
			chunks.push(Bytes::from(format!("--{boundary}--\r\n")));
			let total = chunks.iter().map(|chunk| chunk.len() as u64).sum();
			Ok(BodyPlan {
				content_type: Some(format!("multipart/form-data; boundary={boundary}")),
				chunks,
				total,
			})
		}
	}
}

/// Perform one request. Resolves for every HTTP status; rejects only when no HTTP answer
/// was received or the request was refused or canceled.
async fn execute(
	client: &reqwest::Client,
	request: FetchRequest,
	api_base: &str,
	token: Option<&str>,
	progress: Option<&Channel<UploadProgress>>,
	cancel: Option<oneshot::Receiver<()>>,
) -> Result<FetchResponse, String> {
	let FetchRequest {
		method,
		url,
		headers,
		auth,
		body,
		..
	} = request;
	let target =
		Url::parse(&url).map_err(|_| "That request's address is not a valid URL.".to_string())?;
	let allow = session_allowed(auth, &target, api_base)?;
	let authorization = bearer_header(allow, token);
	let method = reqwest::Method::from_bytes(method.to_ascii_uppercase().as_bytes())
		.map_err(|_| "That request's method is not valid.".to_string())?;
	let is_form = matches!(&body, Some(FetchBody::Form { .. }));
	let mut builder = client.request(method, target);
	for (name, value) in headers {
		let lower = name.to_ascii_lowercase();
		if lower == "authorization" {
			continue;
		}
		if is_form && lower == "content-type" {
			continue;
		}
		let header_name = HeaderName::from_bytes(name.as_bytes())
			.map_err(|_| "A request header is not valid.".to_string())?;
		let header_value = HeaderValue::from_str(&value)
			.map_err(|_| "A request header is not valid.".to_string())?;
		builder = builder.header(header_name, header_value);
	}
	if let Some(authorization) = authorization {
		let header_value = HeaderValue::from_str(&authorization)
			.map_err(|_| "The session could not be attached to the request.".to_string())?;
		builder = builder.header("authorization", header_value);
	}
	if let Some(body) = body {
		let plan = plan_body(body, &new_boundary())?;
		if let Some(content_type) = plan.content_type {
			let header_value = HeaderValue::from_str(&content_type)
				.map_err(|_| "The request body could not be prepared.".to_string())?;
			builder = builder.header("content-type", header_value);
		}
		let total = plan.total;
		builder = builder.body(reqwest::Body::wrap(ChunkedBody::new(
			plan.chunks,
			total,
			progress.cloned(),
		)));
	}
	let work = async {
		let response = builder
			.send()
			.await
			.map_err(|error| format!("The request failed: {}", error.without_url()))?;
		let status = response.status();
		let status_text = status.canonical_reason().unwrap_or("").to_string();
		let mut response_headers = BTreeMap::new();
		for (name, value) in response.headers() {
			let Ok(value) = value.to_str() else {
				continue;
			};
			let entry = response_headers
				.entry(name.as_str().to_ascii_lowercase())
				.or_insert_with(String::new);
			if !entry.is_empty() {
				entry.push_str(", ");
			}
			entry.push_str(value);
		}
		let bytes = response
			.bytes()
			.await
			.map_err(|error| format!("The response could not be read: {}", error.without_url()))?;
		Ok::<FetchResponse, String>(FetchResponse {
			status: status.as_u16(),
			status_text,
			headers: response_headers,
			body: base64::engine::general_purpose::STANDARD.encode(&bytes),
		})
	};
	match cancel {
		Some(receiver) => {
			tokio::select! {
				biased;
				_ = async move { let _ = receiver.await; } => Err(CANCELED.to_string()),
				result = work => result,
			}
		}
		None => work.await,
	}
}

/// Send one HTTP request on the web app's behalf, attaching the session bearer only where
/// it is allowed to go.
#[tauri::command]
pub async fn native_fetch(
	webview: tauri::Webview<tauri::Wry>,
	transport: State<'_, Transport>,
	session: State<'_, Session>,
	request: FetchRequest,
	progress: Option<JavaScriptChannelId>,
) -> Result<FetchResponse, String> {
	let api_base = crate::api_base_url();
	let target = Url::parse(&request.url)
		.map_err(|_| "That request's address is not a valid URL.".to_string())?;
	let token = if session_allowed(request.auth, &target, &api_base)? {
		session.token().await
	} else {
		None
	};
	let id = request.id.clone();
	let channel: Option<Channel<UploadProgress>> =
		progress.map(|progress| progress.channel_on::<tauri::Wry, UploadProgress>(webview));
	let receiver = transport.register(&id)?;
	let _in_flight = InFlight {
		transport: &transport,
		id: &id,
	};
	execute(
		&transport.client,
		request,
		&api_base,
		token.as_deref(),
		channel.as_ref(),
		Some(receiver),
	)
	.await
}

/// Abort an in-flight `native_fetch`. Safe when the request has already finished.
#[tauri::command]
pub fn cancel_native_fetch(transport: State<'_, Transport>, id: String) {
	transport.cancel(&id);
}

#[cfg(test)]
mod tests {
	use std::collections::BTreeMap;
	use std::io::{Read, Write};
	use std::net::{TcpListener, TcpStream};
	use std::sync::mpsc::{self, Receiver};
	use std::sync::{Arc, Mutex};
	use std::time::Duration;

	use base64::Engine as _;
	use tauri::ipc::{Channel, InvokeResponseBody};
	use tokio::sync::oneshot;

	use super::*;

	const FAKE_TOKEN: &str = "FAKE-session-token-EXAMPLE";

	#[derive(Debug)]
	struct Captured {
		path: String,
		headers: Vec<(String, String)>,
		body: Vec<u8>,
	}

	impl Captured {
		fn header(&self, name: &str) -> Option<&str> {
			self.headers
				.iter()
				.find(|(key, _)| key == name)
				.map(|(_, value)| value.as_str())
		}
	}

	fn read_request(stream: &mut TcpStream) -> Captured {
		let mut buffer = Vec::new();
		let mut chunk = [0u8; 4096];
		let header_end = loop {
			let read = stream.read(&mut chunk).unwrap();
			assert!(read > 0, "the client closed before sending headers");
			buffer.extend_from_slice(&chunk[..read]);
			if let Some(index) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
				break index + 4;
			}
		};
		let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
		let path = head
			.split("\r\n")
			.next()
			.and_then(|line| line.split_whitespace().nth(1))
			.unwrap_or("")
			.to_string();
		let mut headers = Vec::new();
		for line in head.split("\r\n").skip(1) {
			if line.is_empty() {
				break;
			}
			if let Some((name, value)) = line.split_once(':') {
				headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
			}
		}
		let length = headers
			.iter()
			.find(|(name, _)| name == "content-length")
			.and_then(|(_, value)| value.parse::<usize>().ok())
			.unwrap_or(0);
		let mut body = buffer[header_end..].to_vec();
		while body.len() < length {
			let read = stream.read(&mut chunk).unwrap();
			if read == 0 {
				break;
			}
			body.extend_from_slice(&chunk[..read]);
		}
		body.truncate(length);
		Captured {
			path,
			headers,
			body,
		}
	}

	fn spawn_server(
		status: &'static str,
		response_headers: &'static str,
		response_body: &'static str,
		delay: Duration,
	) -> (String, Receiver<Captured>) {
		let listener = TcpListener::bind("127.0.0.1:0").unwrap();
		let address = listener.local_addr().unwrap();
		let (sender, receiver) = mpsc::channel();
		std::thread::spawn(move || {
			let (mut stream, _) = listener.accept().unwrap();
			let captured = read_request(&mut stream);
			let _ = sender.send(captured);
			if !delay.is_zero() {
				std::thread::sleep(delay);
			}
			let response = format!(
				"HTTP/1.1 {status}\r\n{response_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
				response_body.len()
			);
			let _ = stream.write_all(response.as_bytes());
			let _ = stream.flush();
		});
		(format!("http://{address}"), receiver)
	}

	fn request(method: &str, url: &str, auth: AuthMode) -> FetchRequest {
		FetchRequest {
			id: "test-request".to_string(),
			method: method.to_string(),
			url: url.to_string(),
			headers: BTreeMap::new(),
			auth,
			body: None,
		}
	}

	#[tokio::test]
	async fn the_session_bearer_is_attached_only_to_the_api_origin() {
		let (base, received) = spawn_server(
			"200 OK",
			"Content-Type: text/plain\r\n",
			"ok",
			Duration::ZERO,
		);
		let client = reqwest::Client::new();
		let mut req = request("GET", &format!("{base}/api/auth/me"), AuthMode::Session);
		req.headers.insert(
			"Authorization".to_string(),
			"Bearer FAKE-other-EXAMPLE".to_string(),
		);
		let response = execute(&client, req, &base, Some(FAKE_TOKEN), None, None)
			.await
			.unwrap();
		assert_eq!(response.status, 200);
		let captured = received.recv().unwrap();
		let expected = format!("Bearer {FAKE_TOKEN}");
		assert_eq!(captured.header("authorization"), Some(expected.as_str()));

		// Same origin is allowed, including the default port spelled out; any other origin
		// is not.
		let base_url = Url::parse("https://anthers.org").unwrap();
		assert!(session_allowed(
			AuthMode::Session,
			&Url::parse("https://anthers.org/api").unwrap(),
			"https://anthers.org"
		)
		.unwrap());
		assert!(session_allowed(
			AuthMode::Session,
			&Url::parse("https://anthers.org:443/api").unwrap(),
			"https://anthers.org"
		)
		.unwrap());
		assert!(!session_allowed(
			AuthMode::None,
			&Url::parse("https://anthers.org/api").unwrap(),
			"https://anthers.org"
		)
		.unwrap());
		assert!(session_allowed(
			AuthMode::Session,
			&Url::parse("http://anthers.org/api").unwrap(),
			"https://anthers.org"
		)
		.is_err());
		assert!(session_allowed(
			AuthMode::Session,
			&Url::parse("https://anthers.org:444/api").unwrap(),
			"https://anthers.org"
		)
		.is_err());
		assert!(session_allowed(
			AuthMode::Session,
			&Url::parse("https://storage.example/upload").unwrap(),
			"https://anthers.org"
		)
		.is_err());
		let _ = base_url;
	}

	#[tokio::test]
	async fn a_none_auth_request_never_carries_the_session() {
		let (base, received) = spawn_server("200 OK", "", "", Duration::ZERO);
		let client = reqwest::Client::new();
		let mut req = request(
			"PUT",
			&format!("{base}/bucket/object?signature=EXAMPLE"),
			AuthMode::None,
		);
		req.headers
			.insert("Authorization".to_string(), format!("Bearer {FAKE_TOKEN}"));
		let response = execute(
			&client,
			req,
			"https://anthers.org",
			Some(FAKE_TOKEN),
			None,
			None,
		)
		.await
		.unwrap();
		assert_eq!(response.status, 200);
		let captured = received.recv().unwrap();
		assert_eq!(captured.header("authorization"), None);
	}

	#[tokio::test]
	async fn a_foreign_origin_session_request_is_refused() {
		let client = reqwest::Client::new();
		let error = execute(
			&client,
			request("GET", "http://127.0.0.1:9/api/auth/me", AuthMode::Session),
			"https://anthers.org",
			Some(FAKE_TOKEN),
			None,
			None,
		)
		.await
		.unwrap_err();
		assert!(
			error.contains("outside the Anthers API"),
			"error was: {error}"
		);
		assert!(
			!error.contains(FAKE_TOKEN),
			"the refusal must not echo the token"
		);
	}

	#[tokio::test]
	async fn an_http_error_status_resolves() {
		let (base, _received) = spawn_server(
			"404 Not Found",
			"Content-Type: application/json\r\n",
			r#"{"error":"nope"}"#,
			Duration::ZERO,
		);
		let client = reqwest::Client::new();
		let response = execute(
			&client,
			request("GET", &format!("{base}/missing"), AuthMode::Session),
			&base,
			Some(FAKE_TOKEN),
			None,
			None,
		)
		.await
		.unwrap();
		assert_eq!(response.status, 404);
		assert_eq!(response.status_text, "Not Found");
		assert_eq!(
			response.headers.get("content-type").map(String::as_str),
			Some("application/json")
		);
		let body = base64::engine::general_purpose::STANDARD
			.decode(&response.body)
			.unwrap();
		assert_eq!(String::from_utf8(body).unwrap(), r#"{"error":"nope"}"#);
	}

	#[test]
	fn the_wrapper_wire_shape_deserializes() {
		let request: FetchRequest = serde_json::from_str(
			r#"{
				"id": "fetch-1-1",
				"method": "POST",
				"url": "https://anthers.org/api/upload",
				"headers": { "Content-Type": "text/plain" },
				"auth": "session",
				"body": {
					"kind": "form",
					"entries": [
						{ "kind": "field", "name": "title", "value": "Hello" },
						{
							"kind": "file",
							"name": "file",
							"filename": "cover.bin",
							"contentType": "application/octet-stream",
							"base64": "YWJj"
						}
					]
				}
			}"#,
		)
		.unwrap();
		assert_eq!(request.auth, AuthMode::Session);
		match request.body.unwrap() {
			FetchBody::Form { entries } => {
				assert_eq!(entries.len(), 2);
				match &entries[1] {
					FormEntry::File {
						filename,
						content_type,
						..
					} => {
						assert_eq!(filename, "cover.bin");
						assert_eq!(content_type, "application/octet-stream");
					}
					_ => panic!("expected a file entry"),
				}
			}
			_ => panic!("expected a form body"),
		}

		let anonymous: FetchRequest = serde_json::from_str(
			r#"{
				"id": "fetch-2-1",
				"method": "PUT",
				"url": "https://storage.example/upload",
				"headers": {},
				"auth": "none"
			}"#,
		)
		.unwrap();
		assert_eq!(anonymous.auth, AuthMode::None);
		assert!(anonymous.body.is_none());

		let response = FetchResponse {
			status: 404,
			status_text: "Not Found".into(),
			headers: BTreeMap::new(),
			body: String::new(),
		};
		let json = serde_json::to_string(&response).unwrap();
		assert!(json.contains("\"statusText\":\"Not Found\""), "{json}");
	}

	#[test]
	fn a_multipart_body_is_encoded_with_its_own_boundary() {
		let plan = plan_body(
			FetchBody::Form {
				entries: vec![
					FormEntry::Field {
						name: "title".into(),
						value: "Hello".into(),
					},
					FormEntry::File {
						name: "file".into(),
						filename: "cover.png".into(),
						content_type: "image/png".into(),
						base64: base64::engine::general_purpose::STANDARD.encode(b"\x89PNG"),
					},
				],
			},
			"test-boundary",
		)
		.unwrap();
		assert_eq!(
			plan.content_type.as_deref(),
			Some("multipart/form-data; boundary=test-boundary")
		);
		let mut expected = Vec::new();
		expected.extend_from_slice(b"--test-boundary\r\n");
		expected
			.extend_from_slice(b"Content-Disposition: form-data; name=\"title\"\r\n\r\nHello\r\n");
		expected.extend_from_slice(b"--test-boundary\r\n");
		expected.extend_from_slice(
			b"Content-Disposition: form-data; name=\"file\"; filename=\"cover.png\"\r\n",
		);
		expected.extend_from_slice(b"Content-Type: image/png\r\n\r\n");
		expected.extend_from_slice(b"\x89PNG");
		expected.extend_from_slice(b"\r\n--test-boundary--\r\n");
		let encoded: Vec<u8> = plan
			.chunks
			.iter()
			.flat_map(|chunk| chunk.to_vec())
			.collect();
		assert_eq!(encoded, expected);
		assert_eq!(plan.total, expected.len() as u64);
	}

	#[tokio::test]
	async fn a_form_request_sends_the_shell_chosen_boundary() {
		let (base, received) = spawn_server("200 OK", "", "", Duration::ZERO);
		let client = reqwest::Client::new();
		let mut req = request("POST", &format!("{base}/api/upload"), AuthMode::Session);
		req.headers
			.insert("Content-Type".to_string(), "text/plain".to_string());
		req.body = Some(FetchBody::Form {
			entries: vec![
				FormEntry::Field {
					name: "title".into(),
					value: "Hello".into(),
				},
				FormEntry::File {
					name: "file".into(),
					filename: "cover.bin".into(),
					content_type: "application/octet-stream".into(),
					base64: base64::engine::general_purpose::STANDARD.encode(b"abc"),
				},
			],
		});
		let response = execute(&client, req, &base, Some(FAKE_TOKEN), None, None)
			.await
			.unwrap();
		assert_eq!(response.status, 200);
		let captured = received.recv().unwrap();
		let content_type = captured.header("content-type").unwrap().to_string();
		let boundary = content_type
			.strip_prefix("multipart/form-data; boundary=")
			.expect("the shell sets a multipart content-type");
		assert!(!boundary.is_empty());
		let body = String::from_utf8_lossy(&captured.body);
		assert!(body.starts_with(&format!("--{boundary}\r\n")));
		assert!(body.contains("name=\"title\"\r\n\r\nHello\r\n"));
		assert!(body.contains("filename=\"cover.bin\""));
		assert!(body.contains("\r\nabc\r\n"));
		assert!(body.ends_with(&format!("--{boundary}--\r\n")));
		assert_eq!(
			captured.header("authorization"),
			Some("Bearer FAKE-session-token-EXAMPLE")
		);
	}

	#[tokio::test]
	async fn an_abort_cancels_an_in_flight_request() {
		let (base, _received) = spawn_server("200 OK", "", "late", Duration::from_millis(1500));
		let client = reqwest::Client::new();
		let url = format!("{base}/slow");
		let base_for_task = base.clone();
		let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
		let work = async move {
			execute(
				&client,
				request("GET", &url, AuthMode::Session),
				&base_for_task,
				Some(FAKE_TOKEN),
				None,
				Some(cancel_rx),
			)
			.await
		};
		let cancel = async move {
			tokio::time::sleep(Duration::from_millis(100)).await;
			let _ = cancel_tx.send(());
		};
		let outcome = tokio::time::timeout(Duration::from_millis(600), async {
			let (outcome, _) = tokio::join!(work, cancel);
			outcome
		})
		.await
		.expect("the request should cancel promptly");
		assert!(outcome.is_err());
		assert_eq!(outcome.unwrap_err(), CANCELED);
	}

	#[tokio::test]
	async fn a_redirect_is_followed() {
		let listener = TcpListener::bind("127.0.0.1:0").unwrap();
		let address = listener.local_addr().unwrap();
		let base = format!("http://{address}");
		let paths = Arc::new(Mutex::new(Vec::new()));
		let seen = paths.clone();
		let target = format!("{base}/final");
		let server = std::thread::spawn(move || {
			for _ in 0..2 {
				let (mut stream, _) = listener.accept().unwrap();
				let captured = read_request(&mut stream);
				seen.lock().unwrap().push(captured.path.clone());
				let response = if captured.path == "/start" {
					format!(
						"HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
					)
				} else {
					"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
						.to_string()
				};
				let _ = stream.write_all(response.as_bytes());
				let _ = stream.flush();
			}
		});
		let client = reqwest::Client::new();
		let response = execute(
			&client,
			request("GET", &format!("{base}/start"), AuthMode::Session),
			&base,
			Some(FAKE_TOKEN),
			None,
			None,
		)
		.await
		.unwrap();
		assert_eq!(response.status, 200);
		let body = base64::engine::general_purpose::STANDARD
			.decode(&response.body)
			.unwrap();
		assert_eq!(String::from_utf8(body).unwrap(), "ok");
		server.join().unwrap();
		assert_eq!(
			*paths.lock().unwrap(),
			vec!["/start".to_string(), "/final".to_string()]
		);
	}

	#[tokio::test]
	async fn upload_progress_is_reported_as_bytes_leave() {
		let (base, received) = spawn_server("200 OK", "", "", Duration::ZERO);
		let payload = vec![b'x'; UPLOAD_CHUNK * 3 + 7];
		let reported: Arc<Mutex<Vec<(u64, Option<u64>)>>> = Arc::new(Mutex::new(Vec::new()));
		let sink = reported.clone();
		let channel: Channel<UploadProgress> = Channel::new(move |body| {
			if let InvokeResponseBody::Json(json) = body {
				let value: serde_json::Value = serde_json::from_str(&json).unwrap();
				let loaded = value["loaded"].as_u64().unwrap();
				let total = value["total"].as_u64();
				sink.lock().unwrap().push((loaded, total));
			}
			Ok(())
		});
		let client = reqwest::Client::new();
		let mut req = request("POST", &format!("{base}/api/upload"), AuthMode::Session);
		req.body = Some(FetchBody::Bytes {
			base64: base64::engine::general_purpose::STANDARD.encode(&payload),
		});
		let response = execute(&client, req, &base, Some(FAKE_TOKEN), Some(&channel), None)
			.await
			.unwrap();
		assert_eq!(response.status, 200);
		let captured = received.recv().unwrap();
		assert_eq!(captured.body, payload);
		let records = reported.lock().unwrap();
		assert!(!records.is_empty(), "progress was never reported");
		let last = records.last().unwrap();
		assert_eq!(last.0, payload.len() as u64);
		assert_eq!(last.1, Some(payload.len() as u64));
		assert!(
			records.windows(2).all(|pair| pair[0].0 < pair[1].0),
			"progress should increase: {records:?}"
		);
	}

	#[test]
	fn a_cancel_that_arrives_before_registration_is_remembered() {
		let transport = Transport::new();
		transport.cancel("early");
		assert!(transport.register("early").is_err());
		// The cancellation is consumed once, so the same id is not held against a later
		// request that happens to reuse it.
		assert!(transport.register("early").is_ok());
	}

	#[tokio::test]
	async fn canceling_a_registered_request_signals_it() {
		let transport = Transport::new();
		let receiver = transport.register("live").unwrap();
		transport.cancel("live");
		assert!(receiver.await.is_ok());
	}
}
