// SPDX-License-Identifier: Apache-2.0

//! Anthers — the mobile shell around the whole Anthers app.
//!
//! It bundles the SAME built web app the browser and the desktop shell serve, so the whole
//! platform travels with the app — reading, watching and creating. This is a consumer of
//! `@anthers/web-shared`, not a fork, and it starts as a one-to-one wrapper: what the shell
//! adds is what a browser tab cannot do, and nothing else.
//!
//! ## Why the app is not just pointed at anthers.org
//!
//! `invoke` is unavailable to remote documents, so native capability would mean opening the
//! IPC boundary to a page served over the internet — an XSS on the site would then reach the
//! device. The SPA is bundled instead. The desktop shell settled this first.
//!
//! ## Why the webview needs the runtime injected
//!
//! A bundled webview serves from `http://tauri.localhost` on Android, where the API origin
//! cannot be sniffed from the document's own host and the `.anthers.org` session cookie is
//! never sent. `apiBaseUrl()` in `@anthers/web-shared` reads `globalThis.__ANTHERS_NATIVE__`
//! for exactly this case, so the shell defines it before any app JS runs — the plugin's
//! `js_init_script` is what guarantees that ordering on every platform.
//!
//! ⭐ **The runtime carries the shell's transport, not the token.** The web app sends every
//! API request and upload through `fetch` on `__ANTHERS_NATIVE__`; the shell performs the
//! request in Rust (`transport.rs`), attaches the bearer from its keystore-backed session
//! itself, and hands back only the HTTP answer. The token never enters JavaScript: there is
//! no `getToken`, no `setToken`, and no script carrying a token literal.

mod auth;
mod browser;
mod keystore;
mod session;
mod transport;

use tauri::{Emitter, Manager};

use auth::PendingCode;
use browser::Browser;
use keystore::Keystore;
use session::Session;
use transport::Transport;

/// The API origin this build talks to. Override at build time:
/// `ANTHERS_API_BASE=https://staging.example.org bunx tauri android build`.
///
/// Debug builds point at the Android emulator's host alias rather than `localhost`, which on
/// a phone is the phone itself.
pub(crate) fn api_base_url() -> String {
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

/// The shape `apiBaseUrl()` reads, defined before any app JS in every webview.
///
/// It carries `fetch`, the shell's transport: the web client sends every API request and
/// upload through this function, it maps the request into the `native_fetch` command with the
/// body base64-encoded for Tauri's JSON IPC, and it maps progress messages and an abort
/// signal back onto the platform's contract. The token is never here — the shell attaches
/// the bearer in Rust (`transport.rs`) after checking the request's origin.
///
/// `clearSession()` gives the web client a native way to drop the stored session without
/// holding a token to clear it with; it invokes `sign_out`, which clears the keystore and
/// the in-process session.
///
/// It also carries the safe-area bridge. The Android WebView does not report the status bar
/// or the navigation bar through `env(safe-area-inset-*)`; `MainActivity` measures the real
/// window insets and exposes them on `__ANTHERS_INSETS__`, and this script is what turns the
/// numbers into the four custom properties the web app's CSS reads. The pull on
/// `DOMContentLoaded` is load-bearing: a native push can land while the document is still the
/// blank one, and a page load discards whatever that document's style said.
fn runtime_script(api_base: &str) -> String {
	let base = serde_json::to_string(api_base).unwrap_or_else(|_| "\"\"".into());
	// `replace` rather than a `format!` string: the script's own braces would all need
	// doubling, and a JS template literal is unreadable enough without that.
	r#"(() => {
	const invoke = (cmd, args) => window.__TAURI_INTERNALS__.invoke(cmd, args);
	const abortError = () => {
		if (typeof DOMException === "function") {
			return new DOMException("Aborted", "AbortError");
		}
		const error = new Error("Aborted");
		error.name = "AbortError";
		return error;
	};
	const bytesToBase64 = (bytes) => {
		let binary = "";
		const step = 0x8000;
		for (let i = 0; i < bytes.length; i += step) {
			binary += String.fromCharCode.apply(null, bytes.subarray(i, i + step));
		}
		return btoa(binary);
	};
	const base64ToBytes = (encoded) => {
		const binary = atob(encoded || "");
		const bytes = new Uint8Array(binary.length);
		for (let i = 0; i < binary.length; i += 1) {
			bytes[i] = binary.charCodeAt(i);
		}
		return bytes;
	};
	const encodeBytes = (value) => {
		if (value instanceof ArrayBuffer) {
			return bytesToBase64(new Uint8Array(value));
		}
		if (ArrayBuffer.isView(value)) {
			return bytesToBase64(new Uint8Array(value.buffer, value.byteOffset, value.byteLength));
		}
		throw new Error("This request body cannot be sent through the shell transport.");
	};
	const wireBody = async (body) => {
		if (!body) return undefined;
		if (body.kind === "text") {
			return { kind: "text", text: String(body.text ?? "") };
		}
		if (body.kind === "bytes") {
			return { kind: "bytes", base64: encodeBytes(body.bytes) };
		}
		if (body.kind === "blob") {
			const bytes = new Uint8Array(await body.blob.arrayBuffer());
			return { kind: "bytes", base64: bytesToBase64(bytes) };
		}
		if (body.kind === "form") {
			const entries = [];
			for (const entry of body.entries || []) {
				if (entry.kind === "field") {
					entries.push({
						kind: "field",
						name: String(entry.name),
						value: String(entry.value),
					});
				} else if (entry.kind === "file") {
					const bytes = new Uint8Array(await entry.blob.arrayBuffer());
					entries.push({
						kind: "file",
						name: String(entry.name),
						filename: String(entry.filename || "blob"),
						contentType: String(entry.contentType || "application/octet-stream"),
						base64: bytesToBase64(bytes),
					});
				}
			}
			return { kind: "form", entries };
		}
		throw new Error("This request body cannot be sent through the shell transport.");
	};
	const wireHeaders = (headers, body) => {
		const out = {};
		let hasContentType = false;
		for (const [name, value] of Object.entries(headers || {})) {
			const lower = name.toLowerCase();
			if (lower === "authorization") continue;
			if (lower === "content-type") hasContentType = true;
			out[name] = String(value);
		}
		if (body && body.kind === "blob" && body.contentType && !hasContentType) {
			out["content-type"] = String(body.contentType);
		}
		if (body && body.kind === "form") {
			for (const name of Object.keys(out)) {
				if (name.toLowerCase() === "content-type") delete out[name];
			}
		}
		return out;
	};
	let nextRequestId = 0;
	const nativeFetch = (request) =>
		new Promise((resolve, reject) => {
			nextRequestId += 1;
			const id = `fetch-${Date.now()}-${nextRequestId}`;
			const signal = request && request.signal;
			let settled = false;
			let started = false;
			let progressId = null;
			let onAbort = null;
			const cleanup = () => {
				if (progressId !== null) {
					try {
						window.__TAURI_INTERNALS__.unregisterCallback(progressId);
					} catch {}
					progressId = null;
				}
				if (signal && onAbort) {
					signal.removeEventListener("abort", onAbort);
				}
			};
			if (signal && signal.aborted) {
				reject(abortError());
				return;
			}
			if (signal) {
				onAbort = () => {
					if (settled) return;
					settled = true;
					if (started) {
						invoke("cancel_native_fetch", { id }).catch(() => {});
					}
					cleanup();
					reject(abortError());
				};
				signal.addEventListener("abort", onAbort, { once: true });
			}
			(async () => {
				let progress = null;
				const callback = request && request.onUploadProgress;
				if (typeof callback === "function") {
					progressId = window.__TAURI_INTERNALS__.transformCallback((event) => {
						if (!event || typeof event !== "object" || !("message" in event)) return;
						const message = event.message;
						if (!message || typeof message.loaded !== "number") return;
						const total = typeof message.total === "number" ? message.total : null;
						callback(message.loaded, total);
					});
					progress = `__CHANNEL__:${progressId}`;
				}
				const body = await wireBody(request && request.body);
				if (settled) return;
				started = true;
				const answer = await invoke("native_fetch", {
					request: {
						id,
						method: String((request && request.method) || "GET").toUpperCase(),
						url: String((request && request.url) || ""),
						headers: wireHeaders(request && request.headers, request && request.body),
						auth: request && request.auth === "session" ? "session" : "none",
						...(body === undefined ? {} : { body }),
					},
					progress,
				});
				if (settled) return;
				settled = true;
				cleanup();
				resolve({
					status: answer.status,
					statusText: answer.statusText || "",
					headers: answer.headers || {},
					body: base64ToBytes(answer.body || ""),
				});
			})().catch((error) => {
				if (settled) return;
				settled = true;
				cleanup();
				const message =
					typeof error === "string"
						? error
						: error && typeof error.message === "string"
							? error.message
							: String(error);
				reject(new Error(message));
			});
		});

	globalThis.__ANTHERS_NATIVE__ = {
		platform: "android",
		apiBaseUrl: __API_BASE__,
		fetch: nativeFetch,
		clearSession: () => invoke("sign_out").then(() => undefined),
	};

	const applyInsets = (payload) => {
		const style = document.documentElement && document.documentElement.style;
		if (!style) return;
		let insets = payload;
		if (!insets) {
			const bridge = globalThis.__ANTHERS_INSETS__;
			if (!bridge) return;
			try {
				insets = JSON.parse(bridge.get());
			} catch {
				return;
			}
		}
		for (const edge of ["top", "right", "bottom", "left"]) {
			const value = Number(insets[edge]);
			if (Number.isFinite(value)) {
				style.setProperty(`--anthers-inset-${edge}`, `${value}px`);
			}
		}
	};
	globalThis.__ANTHERS_APPLY_INSETS__ = applyInsets;
	if (document.readyState === "loading") {
		document.addEventListener("DOMContentLoaded", () => applyInsets());
	} else {
		applyInsets();
	}
	window.addEventListener("resize", () => applyInsets());
})();"#
		.replace("__API_BASE__", &base)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
	let script = runtime_script(&api_base_url());

	tauri::Builder::default()
		// The keystore plugin registers the Kotlin side and keeps its handle. Nothing in the
		// webview can reach it: only this process stores or clears a session.
		.plugin(
			tauri::plugin::Builder::<tauri::Wry>::new("anthers-keystore")
				.setup(|app, api| {
					#[cfg(target_os = "android")]
					{
						let handle =
							api.register_android_plugin("org.anthers.mobile", "KeystorePlugin")?;
						app.manage(Keystore(handle));
					}
					#[cfg(not(target_os = "android"))]
					{
						let _ = api;
						app.manage(Keystore);
					}
					Ok(())
				})
				.build(),
		)
		// The browser handoff. Its own plugin rather than `tauri-plugin-opener`, because the
		// verified `anthers.org` app link makes this app a candidate handler for the very URL
		// the sign-in opens; `browser.rs` carries the whole story.
		.plugin(
			tauri::plugin::Builder::<tauri::Wry>::new("anthers-browser")
				.setup(|app, api| {
					#[cfg(target_os = "android")]
					{
						let handle =
							api.register_android_plugin("org.anthers.mobile", "BrowserPlugin")?;
						app.manage(Browser(handle));
					}
					#[cfg(not(target_os = "android"))]
					{
						let _ = api;
						app.manage(Browser);
					}
					Ok(())
				})
				.build(),
		)
		.plugin(tauri_plugin_opener::init())
		.plugin(tauri_plugin_http::init())
		// Registered before the runtime plugin so a link that launched the app is already
		// available when the webview's script runs.
		.plugin(tauri_plugin_deep_link::init())
		.plugin(
			tauri::plugin::Builder::<tauri::Wry>::new("anthers-runtime")
				.js_init_script(script)
				.build(),
		)
		.setup(|app| {
			app.manage(PendingCode::default());

			// The session is read from the keystore once, on its own thread, and kept in
			// process memory for the transport to attach. The read blocks on the Android main
			// looper (see `keystore.rs`), and requests wait on `Session::token` until it
			// answers, so the first "who am I" after boot does not go out anonymous.
			let session = Session::new();
			let boot = session.clone();
			let store = app.state::<Keystore>().inner().clone();
			std::thread::spawn(move || {
				#[cfg(all(target_os = "android", debug_assertions))]
				eprintln!(
					"[anthers] keystore selftest: {}",
					if store.selftest() { "ok" } else { "FAILED" }
				);
				let present = boot.load(&store);
				#[cfg(all(target_os = "android", debug_assertions))]
				eprintln!(
					"[anthers] stored session: {}",
					if present { "present" } else { "none" }
				);
				#[cfg(not(all(target_os = "android", debug_assertions)))]
				let _ = present;
			});
			app.manage(session);
			app.manage(Transport::new());

			// A link that opens the app while it is running arrives here. The code is kept for
			// the webview to pull on boot AND emitted, because the two cases are different: a
			// cold start has no listener yet, a running app does.
			// 🚨 **The phone opens the app on the callback link and then ignores the code in it.**
			// A one-time code is burned by the first redemption attempt against it, wrong
			// verifier or not, and the phone has two redeemers: the link this event carries, and
			// the poll the sign-in screen runs. The poll is the one that works — it survives a
			// browser that never hands off and a process Android reclaimed — so on Android the
			// link's only job is to bring the app forward, and the poll finishes the sign-in.
			// The desktop has no poll and keeps redeeming from its `anthers://` link.
			use tauri_plugin_deep_link::DeepLinkExt;
			let handle = app.handle().clone();
			app.deep_link().on_open_url(move |event| {
				for url in event.urls() {
					#[cfg(target_os = "android")]
					{
						eprintln!("[anthers] sign-in callback opened the app: {url}");
					}
					#[cfg(not(target_os = "android"))]
					{
						let code = auth::callback_code(&url);
						if let Some(code) = code {
							if let Some(pending) = handle.try_state::<PendingCode>() {
								pending.put(code.clone());
							}
							let _ = handle.emit("desktop-auth-code", code);
						} else {
							eprintln!("[anthers] deep link: {url}");
						}
					}
				}
			});
			Ok(())
		})
		.invoke_handler(tauri::generate_handler![
			auth::begin_sign_in,
			auth::await_sign_in,
			auth::has_pending_sign_in,
			auth::complete_sign_in,
			auth::take_pending_code,
			auth::sign_out,
			transport::native_fetch,
			transport::cancel_native_fetch
		])
		.run(tauri::generate_context!())
		.expect("error while running the Anthers mobile shell");
}

#[cfg(test)]
mod tests {
	/// The runtime injected into every webview must not hand the page the session, and must
	/// carry the transport the web client sends every request and upload through.
	#[test]
	fn the_runtime_never_hands_the_page_the_token() {
		let script = super::runtime_script("https://anthers.org");
		for forbidden in ["getToken", "setToken", "whenTokenReady", "session_token"] {
			assert!(
				!script.contains(forbidden),
				"the injected runtime still exposes {forbidden}"
			);
		}
		assert!(script.contains("apiBaseUrl"));
		assert!(script.contains("fetch:"));
		assert!(script.contains("clearSession"));
	}

	/// The two properties a packaged build must keep, asserted beside the config they
	/// live in: a content security policy is set, and the window has no command that
	/// opens an address or spawns anything. The policy's sources are read rather than
	/// restated, so a later edit that relaxes one stays visible in its own diff; what
	/// fails here is a policy that quietly returns to `null`.
	#[test]
	fn the_window_runs_under_a_policy_and_opens_nothing() {
		let conf_text =
			std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tauri.conf.json"))
				.unwrap();
		let conf: serde_json::Value = serde_json::from_str(&conf_text).unwrap();
		let csp = &conf["app"]["security"]["csp"];
		assert!(csp.is_object(), "a packaged build runs under a CSP");
		assert_eq!(csp["default-src"], "'self'");
		assert_eq!(csp["object-src"], "'none'");
		assert_eq!(csp["base-uri"], "'none'");
		assert!(
			!csp.to_string().contains("unsafe-eval"),
			"the release policy never allows eval"
		);

		let caps_text = std::fs::read_to_string(concat!(
			env!("CARGO_MANIFEST_DIR"),
			"/capabilities/default.json"
		))
		.unwrap();
		let caps: serde_json::Value = serde_json::from_str(&caps_text).unwrap();
		let permissions: Vec<&str> = caps["permissions"]
			.as_array()
			.expect("the default capability lists its permissions")
			.iter()
			.filter_map(|p| p.as_str())
			.collect();
		assert!(
			!permissions
				.iter()
				.any(|p| p.starts_with("opener") || p.starts_with("shell")),
			"the window opens nothing and spawns nothing: {permissions:?}"
		);
	}

	/// Media elements must be allowed to follow delivery's redirect.
	///
	/// Every audio and video route answers with a 302 to a short-lived signed object on the
	/// storage endpoint, and a media element follows that redirect itself. CSP checks the
	/// redirected address against `media-src`, so a policy naming only the API origin blocks
	/// the bytes after the API has already admitted the request. The storage origin is read
	/// out of `connect-src` rather than restated: the two entries are the same deployment
	/// constant, and a move that updates one without the other is exactly this regression.
	#[test]
	fn media_elements_may_follow_delivery_to_the_storage_endpoint() {
		let conf_text =
			std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tauri.conf.json"))
				.unwrap();
		let conf: serde_json::Value = serde_json::from_str(&conf_text).unwrap();
		let csp = &conf["app"]["security"]["csp"];

		let media = csp["media-src"]
			.as_str()
			.expect("media-src is a source list");
		let connect = csp["connect-src"]
			.as_str()
			.expect("connect-src is a source list");
		let storage = connect
			.split_whitespace()
			.find(|source| source.ends_with(".r2.cloudflarestorage.com"))
			.unwrap_or_else(|| panic!("connect-src names the signed-media host: {connect}"));
		assert!(
			media.split_whitespace().any(|source| source == storage),
			"media-src admits the host a delivery redirect lands on ({storage}): {media}"
		);
		assert!(
			media.split_whitespace().any(|source| source == "blob:"),
			"media-src admits the blob a MediaSource player attaches: {media}"
		);
	}
}
