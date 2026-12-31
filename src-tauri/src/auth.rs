// SPDX-License-Identifier: Apache-2.0

//! Signing in, the shell's half.
//!
//! The protocol is the desktop's, because the platform already speaks it and a second one
//! would be a second thing to keep true. `POST /api/auth/desktop/start` takes a PKCE
//! challenge; the person confirms in the **system browser**, at whichever server holds their
//! identity, because a password typed into this webview would be a second host asking for a
//! credential it is not the authority on; the browser hands back a one-time code, and
//! `POST /api/auth/desktop/exchange` trades code + verifier for a session token.
//!
//! 🚨 **The verifier never leaves this process.** That is what makes a stolen callback code
//! useless: on Android any app may claim a custom scheme, so the callback rides a verified
//! `https://anthers.org` link rather than `anthers://`, and the code alone does not redeem.
//!
//! ⚠️ **The command names are the desktop's** (`begin_sign_in`, `complete_sign_in`,
//! `take_pending_code`, `sign_out`) and the event is `desktop-auth-code`, because
//! `@anthers/web-shared`'s `desktop.ts` already invokes exactly those. Matching them is why
//! the sign-in surface needed no change to run on a phone.
//!
//! ⭐ **The same handoff carries a publishing grant.** `purpose=publish` asks the authorize
//! page to get the identity server's consent for the account the app already holds; the
//! callback mints the one-time code, and the same poll redeems it. Nothing about the grant
//! happens inside this webview.
//!
//! ⭐ **The session never reaches the webview.** A redemption writes the token to the
//! keystore and reports only how it persisted; `transport.rs` attaches the bearer to API
//! calls itself, so no token exists in JavaScript.

use std::path::PathBuf;
use std::sync::Mutex;

use serde::Serialize;
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Manager, State};

use crate::browser::Browser;
use crate::keystore::Keystore;
use crate::session::Session;

/// What the shell needs to finish a sign-in it started: the verifier it must prove, and the
/// challenge the server knows the enrollment by.
#[derive(serde::Serialize, serde::Deserialize)]
struct Pending {
	verifier: String,
	challenge: String,
}

/// Where the sign-in in flight is kept.
///
/// 🚨 **On disk, not in memory, because the process is expected to die mid-flow.** The handoff
/// sends the person to a browser, and Android is free to reclaim this app while they are there;
/// state that lived only in a `Mutex` was gone by the time the sign-in finished, which is why a
/// completed sign-in ended at "This sign-in didn't start here". The app's private data directory
/// is the same place the session token's encrypted copy lives; this value is weaker than that
/// one and worth less: it expires with the challenge and is useless without the code.
fn pending_file(app: &AppHandle) -> Result<PathBuf, String> {
	app.path()
		.app_data_dir()
		.map(|dir| dir.join("sign-in-pending.json"))
		.map_err(|e| format!("Could not reach the app's data directory: {e}"))
}

fn remember_pending(app: &AppHandle, pending: &Pending) -> Result<(), String> {
	let path = pending_file(app)?;
	if let Some(dir) = path.parent() {
		std::fs::create_dir_all(dir).map_err(|e| format!("Could not keep the request: {e}"))?;
	}
	let body =
		serde_json::to_string(pending).map_err(|e| format!("Could not keep the request: {e}"))?;
	std::fs::write(&path, body).map_err(|e| format!("Could not keep the request: {e}"))
}

/// What this app is waiting to redeem, read without consuming it, so a poll can retry.
fn read_pending(app: &AppHandle) -> Option<Pending> {
	let path = pending_file(app).ok()?;
	let body = std::fs::read_to_string(&path).ok()?;
	serde_json::from_str(&body).ok()
}

/// Forget the sign-in, once its code has been redeemed.
///
/// ⚠️ **Called after a successful exchange, never before it.** Dropping the record first would
/// make a transient network failure at the exchange unrecoverable — the person would be signed
/// in at their identity server and have to start the whole ceremony again.
fn forget_pending(app: &AppHandle) {
	if let Ok(path) = pending_file(app) {
		let _ = std::fs::remove_file(path);
	}
}

/// A callback code that arrived before the webview was listening — the link that launched
/// the app, most often. The webview pulls it once on boot.
#[derive(Default)]
pub struct PendingCode(Mutex<Option<String>>);

impl PendingCode {
	/// Keep a code for the webview to pull on boot. Later arrivals replace earlier ones: only
	/// the newest can still be redeemed.
	pub fn put(&self, code: String) {
		if let Ok(mut slot) = self.0.lock() {
			*slot = Some(code);
		}
	}
}

/// What a completed sign-in reports to JavaScript: only how the session persisted.
///
/// 🚨 **No token, by construction.** The token is written into the keystore and the
/// in-process session before this is returned; the web client learns it is signed in by
/// asking `/api/auth/me` through the shell's transport, not by being handed a credential.
#[derive(Serialize)]
pub struct SignInResult {
	/// The label the web app already knows: a store that outlives the process. "memoryOnly"
	/// is what the desktop reports when no keychain is available; there is no equivalent
	/// here, because a phone always has a keystore.
	pub persistence: Persistence,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Persistence {
	Keychain,
}

/// Where the authorize page lives — the CONSUMER SITE's origin, which is not the API's.
///
/// In production they are the same apex origin; in development they are not, and building
/// this URL from the API base opens a route the API does not serve.
fn web_base_url() -> String {
	option_env!("ANTHERS_WEB_BASE")
		.map(str::to_string)
		.unwrap_or_else(|| {
			if cfg!(debug_assertions) {
				"http://10.0.2.2:3000".to_string()
			} else {
				"https://anthers.org".to_string()
			}
		})
}

fn api_base_url() -> String {
	option_env!("ANTHERS_API_BASE")
		.map(str::to_string)
		.unwrap_or_else(|| {
			if cfg!(debug_assertions) {
				"http://10.0.2.2:8000".to_string()
			} else {
				"https://anthers.org".to_string()
			}
		})
}

fn random_hex() -> String {
	let mut bytes = [0u8; 32];
	getrandom::getrandom(&mut bytes).expect("the OS has no randomness");
	bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256_hex(input: &str) -> String {
	let digest = Sha256::digest(input.as_bytes());
	digest.iter().map(|b| format!("{b:02x}")).collect()
}

async fn post_json(
	url: &str,
	body: &serde_json::Value,
	token: Option<&str>,
) -> Result<tauri_plugin_http::reqwest::Response, String> {
	let mut request = tauri_plugin_http::reqwest::Client::new()
		.post(url)
		.header("Content-Type", "application/json");
	if let Some(token) = token {
		request = request.header("Authorization", format!("Bearer {token}"));
	}
	request
		.body(body.to_string())
		.send()
		.await
		.map_err(|e| format!("Could not reach Anthers: {e}"))
}

async fn get_json(url: &str) -> Result<tauri_plugin_http::reqwest::Response, String> {
	tauri_plugin_http::reqwest::Client::new()
		.get(url)
		.send()
		.await
		.map_err(|e| format!("Could not reach Anthers: {e}"))
}

/// The authorize page URL for one handoff.
///
/// `purpose` is `login` for the sign-in this page was built for and `publish` for the grant
/// that reuses it. The handle rides along for the sign-in flow's own field; a publishing
/// grant takes its account from the enrollment the app bound at start, never from the URL.
fn authorize_url(
	web_base: &str,
	challenge: &str,
	handle: &str,
	purpose: &str,
) -> Result<String, String> {
	let mut url = tauri::Url::parse(&format!("{web_base}/desktop/authorize"))
		.map_err(|e| format!("Could not open your browser: {e}"))?;
	{
		let mut query = url.query_pairs_mut();
		query.append_pair("challenge", challenge);
		query.append_pair("redirect", "mobile");
		if !handle.is_empty() {
			query.append_pair("handle", handle);
		}
		if purpose == "publish" {
			query.append_pair("purpose", "publish");
		}
	}
	Ok(url.to_string())
}

/// Mint a PKCE challenge, register it with the server, and open the authorize page in the
/// system browser. Returns the opened URL so the UI can offer it as copyable text — a button
/// that silently does nothing on a device with no browser handler is a dead end.
#[tauri::command]
pub async fn begin_sign_in(
	app: AppHandle,
	browser: State<'_, Browser>,
	session: State<'_, Session>,
	handle: String,
	label: String,
	purpose: Option<String>,
) -> Result<String, String> {
	let purpose = purpose.unwrap_or_else(|| "login".into());
	if purpose != "login" && purpose != "publish" {
		return Err("Unknown sign-in purpose.".into());
	}
	// A publishing grant is bound to the account this app is signed in as; the start call
	// carries the session so the server can bind it. A sign-in has no session yet.
	let token = if purpose == "publish" {
		Some(
			session
				.token()
				.await
				.ok_or("Sign in before giving the permission.")?,
		)
	} else {
		None
	};
	let verifier = random_hex();
	let challenge = sha256_hex(&verifier);

	let res = post_json(
		&format!("{}/api/auth/desktop/start", api_base_url()),
		&serde_json::json!({ "challenge": challenge, "label": label, "purpose": purpose }),
		token.as_deref(),
	)
	.await?;
	if !res.status().is_success() {
		return Err(format!("Anthers refused the request ({})", res.status()));
	}

	// Only keep the sign-in once the server has accepted its challenge, so a failed start
	// cannot leave a stale verifier a later redemption would try to spend.
	remember_pending(
		&app,
		&Pending {
			verifier: verifier.clone(),
			challenge: challenge.clone(),
		},
	)?;

	// `redirect=mobile` is what tells the page to answer on the app link rather than on the
	// desktop's custom scheme, and `handle` is what lets a browser with no Anthers session
	// start the OAuth at the person's own identity server instead of bouncing to `/login`.
	// `purpose=publish` is the same handoff asking the browser to authorize the publishing
	// grant for the account the app already holds. See `DesktopAuthorizePage` in the platform
	// repository.
	let url = authorize_url(&web_base_url(), &challenge, &handle, &purpose)?;
	// 🚨 **`Browser`, never a plain `ACTION_VIEW`.** This app answers verified `anthers.org`
	// links, so the authorize page it is handing over is a URL this app is a handler for: an
	// ordinary view intent resolves back into it, the window stays put, and the person has to
	// copy the link out by hand. `browser.rs` excludes this package before choosing.
	browser
		.open(&url)
		.map_err(|e| format!("Could not open your browser: {e}"))?;
	Ok(url)
}

/// Trade a one-time code and its verifier for a session, and keep the session.
async fn exchange_session(
	app: &AppHandle,
	store: &Keystore,
	session: &Session,
	code: &str,
	verifier: &str,
) -> Result<SignInResult, String> {
	let res = post_json(
		&format!("{}/api/auth/desktop/exchange", api_base_url()),
		&serde_json::json!({ "code": code, "verifier": verifier }),
		None,
	)
	.await?;
	if !res.status().is_success() {
		return Err("That approval is no longer valid. Try again.".into());
	}

	let text = res
		.text()
		.await
		.map_err(|e| format!("Unexpected reply from Anthers: {e}"))?;
	let body: serde_json::Value =
		serde_json::from_str(&text).map_err(|e| format!("Unexpected reply from Anthers: {e}"))?;
	let token = body
		.get("token")
		.and_then(|t| t.as_str())
		.ok_or("Anthers did not return a session.")?;

	store.write(token)?;
	session.set(token.to_string());

	// 🚨 **Reload the page into its signed-in self, rather than asking it to notice.** The
	// exchange usually finishes while the browser still owns the screen, and Android freezes a
	// backgrounded WebView: a React state update or a promise continuation queued there may
	// never run, which is how a session that existed on the server and in the keystore still
	// showed as a signed-out app. A reload is not a hint. It runs when the page next has a
	// thread, and the fresh page boots against the session the shell already holds through
	// the transport, which cannot be mistimed.
	if let Some(window) = app.get_webview_window("main") {
		let _ = app.run_on_main_thread(move || {
			let _ = window.eval("window.location.reload()");
		});
	}

	Ok(SignInResult {
		persistence: Persistence::Keychain,
	})
}

/// Redeem a callback code for the session, and keep the session.
#[tauri::command]
pub async fn complete_sign_in(
	app: AppHandle,
	store: State<'_, Keystore>,
	session: State<'_, Session>,
	code: String,
) -> Result<SignInResult, String> {
	let pending =
		read_pending(&app).ok_or("This request didn't start here. Try again from the app.")?;
	let result = exchange_session(&app, &store, &session, &code, &pending.verifier).await?;
	forget_pending(&app);
	Ok(result)
}

/// Wait for the enrollment to be approved, then redeem it.
///
/// 🚨 **The server is asked, rather than waited on.** The alternative — a one-time code handed
/// back over a verified `anthers.org` app link — needs a browser that hands off and a process
/// Android has not reclaimed, and one failure among those leaves the person signed in on the
/// web and signed out in the app with nothing to retry. Polling the challenge this app itself
/// registered makes the browser only the place a password is typed.
#[tauri::command]
pub async fn await_sign_in(
	app: AppHandle,
	store: State<'_, Keystore>,
	session: State<'_, Session>,
) -> Result<SignInResult, String> {
	let pending =
		read_pending(&app).ok_or("This request didn't start here. Try again from the app.")?;
	let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10 * 60);
	loop {
		if std::time::Instant::now() >= deadline {
			return Err("That approval took too long. Start it again from this screen.".into());
		}
		match get_json(&format!(
			"{}/api/auth/desktop/poll/{}",
			api_base_url(),
			pending.challenge
		))
		.await
		{
			// 202: the browser leg has not been approved yet. Anything else is an answer.
			Ok(res) if res.status().as_u16() == 202 => {}
			Ok(res) if res.status().is_success() => {
				let text = res
					.text()
					.await
					.map_err(|e| format!("Unexpected reply from Anthers: {e}"))?;
				let body: serde_json::Value = serde_json::from_str(&text)
					.map_err(|e| format!("Unexpected reply from Anthers: {e}"))?;
				if let Some(code) = body.get("code").and_then(|code| code.as_str()) {
					let result =
						exchange_session(&app, &store, &session, code, &pending.verifier).await?;
					forget_pending(&app);
					return Ok(result);
				}
			}
			// A challenge the server no longer holds: it expired, or another path redeemed it.
			Ok(_) => return Err("That approval expired. Start it again from this screen.".into()),
			// A network blip is not an answer; keep asking until the deadline.
			Err(_) => {}
		}
		tokio::time::sleep(std::time::Duration::from_secs(2)).await;
	}
}

/// Whether a sign-in is still waiting to be redeemed, so a launch can resume waiting for it.
#[tauri::command]
pub fn has_pending_sign_in(app: AppHandle) -> bool {
	read_pending(&app).is_some()
}

/// A code that arrived before the webview could listen, taken once.
#[tauri::command]
pub fn take_pending_code(code: State<'_, PendingCode>) -> Option<String> {
	code.0.lock().ok().and_then(|mut slot| slot.take())
}

/// Drop the stored session. Safe even when the server-side revocation failed.
///
/// The web client reaches this through the runtime's `clearSession()`, so signing out works
/// without a token in JavaScript.
#[tauri::command]
pub async fn sign_out(
	store: State<'_, Keystore>,
	session: State<'_, Session>,
) -> Result<(), String> {
	store.clear()?;
	session.clear();
	Ok(())
}

/// The one-time code out of an app link, when it is the one this app is waiting for.
///
/// Only `https://anthers.org/auth/callback?code=…` counts. The host is checked rather than
/// assumed because the intent filter is not the only way a URL reaches `on_open_url`, and a
/// code from somewhere else is not one this process minted a verifier for.
pub fn callback_code(url: &tauri::Url) -> Option<String> {
	if url.scheme() != "https" || url.host_str() != Some("anthers.org") {
		return None;
	}
	if url.path() != "/auth/callback" {
		return None;
	}
	url.query_pairs()
		.find(|(key, _)| key == "code")
		.map(|(_, value)| value.into_owned())
		.filter(|code| !code.is_empty())
}

#[cfg(test)]
mod tests {
	use std::collections::HashMap;

	use super::{authorize_url, callback_code};
	use tauri::Url;

	fn code(url: &str) -> Option<String> {
		callback_code(&Url::parse(url).unwrap())
	}

	#[test]
	fn reads_the_code_the_authorize_page_hands_back() {
		assert_eq!(
			code("https://anthers.org/auth/callback?code=abc123").as_deref(),
			Some("abc123")
		);
		assert_eq!(
			code("https://anthers.org/auth/callback?state=x&code=abc123").as_deref(),
			Some("abc123")
		);
	}

	#[test]
	fn refuses_anything_that_is_not_this_callback() {
		// A different host, a different scheme, a different path, a missing code: none of them
		// is a code this process minted a verifier for, and redeeming one would be trusting a
		// link somebody else composed.
		assert_eq!(
			code("https://anthers.example/auth/callback?code=abc123"),
			None
		);
		assert_eq!(code("https://evil.example/auth/callback?code=abc123"), None);
		assert_eq!(code("http://anthers.org/auth/callback?code=abc123"), None);
		assert_eq!(code("https://anthers.org/works/abc?code=abc123"), None);
		assert_eq!(code("https://anthers.org/auth/callback"), None);
		assert_eq!(code("https://anthers.org/auth/callback?code="), None);
	}

	#[test]
	fn a_publish_grant_carries_its_purpose_and_the_apps_handle() {
		let url = authorize_url(
			"https://anthers.org",
			"abc123",
			"alice.anthers.social",
			"publish",
		)
		.unwrap();
		let parsed = Url::parse(&url).unwrap();
		let params: HashMap<_, _> = parsed.query_pairs().into_owned().collect();
		assert_eq!(params.get("challenge").map(String::as_str), Some("abc123"));
		assert_eq!(
			params.get("handle").map(String::as_str),
			Some("alice.anthers.social")
		);
		assert_eq!(params.get("redirect").map(String::as_str), Some("mobile"));
		assert_eq!(params.get("purpose").map(String::as_str), Some("publish"));
	}

	/// The sign-in result reaches JavaScript in the webview, so it must carry the persistence
	/// answer and never the session itself.
	#[test]
	fn a_sign_in_result_carries_no_token() {
		let result = super::SignInResult {
			persistence: super::Persistence::Keychain,
		};
		let json = serde_json::to_string(&result).unwrap();
		assert_eq!(json, r#"{"persistence":"keychain"}"#);
	}

	#[test]
	fn a_sign_in_does_not_claim_a_purpose() {
		let url = authorize_url(
			"https://anthers.org",
			"abc123",
			"alice.anthers.social",
			"login",
		)
		.unwrap();
		let parsed = Url::parse(&url).unwrap();
		let params: HashMap<_, _> = parsed.query_pairs().into_owned().collect();
		assert_eq!(params.get("challenge").map(String::as_str), Some("abc123"));
		assert_eq!(
			params.get("handle").map(String::as_str),
			Some("alice.anthers.social")
		);
		assert!(!params.contains_key("purpose"));
	}
}
