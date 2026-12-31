// SPDX-License-Identifier: Apache-2.0

//! The session the shell holds on the page's behalf.
//!
//! The token's durable home is the Android keystore (`keystore.rs`), and only this process
//! ever reads it. The webview never sees the token: `transport.rs` attaches the bearer to
//! API requests itself, and the sign-in commands report only how the session persisted.
//!
//! An in-memory copy exists because a keystore read decrypts on the Android main thread and
//! every API request must not pay for that. The startup read fills it once, on its own
//! thread; every write and clear in `auth.rs` updates both the keystore and this copy.

use std::sync::{Arc, Mutex};

use tokio::sync::watch;

use crate::keystore::Keystore;

#[derive(Clone)]
pub struct Session {
	inner: Arc<Inner>,
}

struct Inner {
	state: Mutex<State>,
	/// Whether the startup keystore read has answered. Requests wait for this so the first
	/// "who am I" after boot does not go out anonymous and render a session as signed out.
	ready: watch::Sender<bool>,
}

struct State {
	token: Option<String>,
	/// Whether a sign-in or sign-out has already written the session. The startup read must
	/// not overwrite that answer with whatever the keystore held when it began.
	touched: bool,
}

impl Session {
	pub fn new() -> Self {
		let (ready, _) = watch::channel(false);
		Self {
			inner: Arc::new(Inner {
				state: Mutex::new(State {
					token: None,
					touched: false,
				}),
				ready,
			}),
		}
	}

	/// Read the stored session once, from the thread the caller put this on, and answer
	/// whether a session is present afterwards.
	///
	/// 🚨 **On a worker thread, never the main one.** The keystore call blocks on the
	/// Android main looper (see `keystore.rs`); `ready` is always signaled afterwards, even
	/// when there is no session, so nobody waits forever on a signed-out device.
	pub fn load(&self, store: &Keystore) -> bool {
		let token = store.read();
		let present = {
			let mut state = self
				.inner
				.state
				.lock()
				.unwrap_or_else(|poisoned| poisoned.into_inner());
			if !state.touched {
				state.token = token;
			}
			state.token.is_some()
		};
		self.inner.ready.send_replace(true);
		present
	}

	/// The token, waiting for the startup read if it has not answered yet.
	pub async fn token(&self) -> Option<String> {
		let mut ready = self.inner.ready.subscribe();
		let _ = ready.wait_for(|loaded| *loaded).await;
		self.inner
			.state
			.lock()
			.unwrap_or_else(|poisoned| poisoned.into_inner())
			.token
			.clone()
	}

	/// Keep a freshly redeemed token, once it is safely in the keystore.
	pub fn set(&self, token: String) {
		{
			let mut state = self
				.inner
				.state
				.lock()
				.unwrap_or_else(|poisoned| poisoned.into_inner());
			state.token = Some(token);
			state.touched = true;
		}
		self.inner.ready.send_replace(true);
	}

	/// Forget the token, once the keystore has cleared.
	pub fn clear(&self) {
		{
			let mut state = self
				.inner
				.state
				.lock()
				.unwrap_or_else(|poisoned| poisoned.into_inner());
			state.token = None;
			state.touched = true;
		}
		self.inner.ready.send_replace(true);
	}
}

impl Default for Session {
	fn default() -> Self {
		Self::new()
	}
}

#[cfg(all(test, not(target_os = "android")))]
mod tests {
	use super::{Keystore, Session};

	#[tokio::test]
	async fn a_request_waits_for_the_startup_read() {
		let session = Session::new();
		let waiting = session.clone();
		let task = tokio::spawn(async move { waiting.token().await });
		tokio::task::yield_now().await;
		assert!(
			!task.is_finished(),
			"a request must wait for the startup read"
		);
		let _ = session.load(&Keystore);
		assert_eq!(task.await.unwrap(), None);
	}

	#[tokio::test]
	async fn a_sign_in_before_the_startup_read_is_not_overwritten() {
		let session = Session::new();
		session.set("FAKE-session-token-EXAMPLE".to_string());
		let _ = session.load(&Keystore);
		assert_eq!(
			session.token().await.as_deref(),
			Some("FAKE-session-token-EXAMPLE")
		);
	}

	#[tokio::test]
	async fn a_sign_out_before_the_startup_read_stays_signed_out() {
		let session = Session::new();
		session.set("FAKE-session-token-EXAMPLE".to_string());
		session.clear();
		let _ = session.load(&Keystore);
		assert_eq!(session.token().await, None);
	}
}
