//! The outgoing half of the cabinet host bridge (`INTEGRATION.md` §6): the iframe tells the page
//! that embeds it how its collaboration session is doing.
//!
//! - `photocraft:session-state` on every change of the connection's status:
//!   `{"type":"photocraft:session-state","status":"connecting"|"online"|"error",
//!   "participants":[…],"error":"…"?}`. A publication refusal that ends the lane is an `error`
//!   with its reason, so the cabinet can ask for a new session (M96, ADR-0077).
//! - `photocraft:presence` when the room's people change (a join, a leave, a role): the same
//!   `participants` array, without the status.
//!
//! A participant is `{"peer":"…","role":"owner"|"editor"|"viewer","self":true|false}`: the relay's
//! peer id the app already shows, never the author's address or the host-bridge token (ADR-0008:
//! the token authenticates the cabinet's session and stays out of messages, URLs and logs).
//!
//! The bridge is a plain value over a [`Sink`]: the browser posts to the same-origin parent
//! window, and tests record the messages without a browser. A page without `?host=parent` (or
//! with a parent on another origin, or a build without the `collab` feature) has no bridge, so
//! nothing is posted and the single-user app is unchanged.

use serde_json::{Map, Value};

/// `photocraft:session-state`, app → host.
pub const SESSION_STATE: &str = "photocraft:session-state";

/// `photocraft:presence`, app → host.
pub const PRESENCE: &str = "photocraft:presence";

/// The connection status the cabinet shows in its own participant pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// The socket is dialling, joining or reconnecting.
    Connecting,
    /// The replica is joined and syncing.
    Online,
    /// The lane stopped, or the relay refused an operation in a way the page cannot retry.
    Error,
}

impl Status {
    /// The `status` field's value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Status::Connecting => "connecting",
            Status::Online => "online",
            Status::Error => "error",
        }
    }
}

/// One person in the room, as the cabinet's UI lists them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Peer {
    /// The relay's identifier for the peer (the app's own participants panel shows it too).
    pub peer: String,
    /// `owner`, `editor` or `viewer`.
    pub role: String,
    /// Whether this row is the page's own peer.
    pub is_self: bool,
}

impl Peer {
    fn to_value(&self) -> Value {
        let mut value = Map::new();
        value.insert("peer".to_owned(), Value::String(self.peer.clone()));
        value.insert("role".to_owned(), Value::String(self.role.clone()));
        value.insert("self".to_owned(), Value::Bool(self.is_self));
        Value::Object(value)
    }
}

fn peers_value(participants: &[Peer]) -> Value {
    Value::Array(participants.iter().map(Peer::to_value).collect())
}

fn message(kind: &str, fields: &[(&str, Value)]) -> String {
    let mut value = Map::new();
    value.insert("type".to_owned(), Value::String(kind.to_owned()));
    for (name, field) in fields {
        value.insert((*name).to_owned(), field.clone());
    }
    Value::Object(value).to_string()
}

/// What the page says about its connection: the contract's `photocraft:session-state`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionState {
    /// The connection's status.
    pub status: Status,
    /// Who is in the room right now (the same array `photocraft:presence` carries).
    pub participants: Vec<Peer>,
    /// Why the lane stopped, for [`Status::Error`].
    pub error: Option<String>,
}

impl SessionState {
    /// The socket is dialling, joining or reconnecting.
    pub fn connecting(participants: Vec<Peer>) -> SessionState {
        SessionState { status: Status::Connecting, participants, error: None }
    }

    /// The replica is joined.
    pub fn online(participants: Vec<Peer>) -> SessionState {
        SessionState { status: Status::Online, participants, error: None }
    }

    /// The lane cannot continue; `error` is the reason the cabinet acts on.
    pub fn error(error: impl Into<String>, participants: Vec<Peer>) -> SessionState {
        SessionState { status: Status::Error, participants, error: Some(error.into()) }
    }

    /// The message as the parent window receives it.
    pub fn to_message(&self) -> String {
        let mut fields = vec![("status", Value::String(self.status.as_str().to_owned())), ("participants", peers_value(&self.participants))];
        if let Some(error) = &self.error {
            fields.push(("error", Value::String(error.clone())));
        }
        message(SESSION_STATE, &fields)
    }

    /// What a repeat of this state must match to stay unsent: the status and the reason, not the
    /// people (a presence change has its own message).
    fn key(&self) -> (Status, &str) {
        (self.status, self.error.as_deref().unwrap_or(""))
    }
}

/// Where the bridge's messages go. The browser implementation posts to the parent window; tests
/// record them.
pub trait Sink {
    /// Post one JSON message to the host.
    fn post(&self, message: String);
}

/// The bridge's memory: the last status and the last people, so a frame loop that reports every
/// pass does not spam the cabinet. Without a sink (an unframed page) nothing is posted.
pub struct Bridge<S: Sink> {
    sink: Option<S>,
    state: Option<(Status, String)>,
    presence: Option<Vec<Peer>>,
}

impl<S: Sink> Bridge<S> {
    /// A bridge for a page framed by the cabinet (`?host=parent`, same origin).
    pub fn hosted(sink: S) -> Bridge<S> {
        Bridge { sink: Some(sink), state: None, presence: None }
    }

    /// No host: every report is dropped, and the page stays the single-user app.
    #[cfg(test)]
    pub fn unhosted() -> Bridge<S> {
        Bridge { sink: None, state: None, presence: None }
    }

    /// Report the connection's status; posts `photocraft:session-state` when the status or the
    /// reason changed. Returns whether a message was posted.
    pub fn state(&mut self, state: SessionState) -> bool {
        if self.sink.is_none() {
            return false;
        }
        let (status, reason) = state.key();
        if self.state.as_ref().is_some_and(|(last, last_reason)| *last == status && last_reason.as_str() == reason) {
            return false;
        }
        self.state = Some((status, reason.to_owned()));
        self.post(state.to_message())
    }

    /// Report who is in the room; posts `photocraft:presence` when the list changed (a join, a
    /// leave, a role). Returns whether a message was posted.
    pub fn presence(&mut self, participants: &[Peer]) -> bool {
        if self.sink.is_none() {
            return false;
        }
        if self.presence.as_deref() == Some(participants) {
            return false;
        }
        self.presence = Some(participants.to_vec());
        self.post(message(PRESENCE, &[("participants", peers_value(participants))]))
    }

    fn post(&self, message: String) -> bool {
        match &self.sink {
            Some(sink) => {
                sink.post(message);
                true
            }
            None => false,
        }
    }
}

/// The browser's [`Sink`]: the same-origin parent window of the embedded page.
#[cfg(all(target_arch = "wasm32", feature = "collab"))]
mod browser {
    use wasm_bindgen::JsValue;

    use super::Sink;

    /// The parent window this page may post to.
    pub enum ParentSink {
        /// The page is framed by a same-origin parent.
        Parent { parent: web_sys::Window, origin: String },
        /// Not framed, framed by itself, or framed by another origin (the browser would drop the
        /// message, and only this origin is answered).
        None,
    }

    impl ParentSink {
        /// Find the parent window, if any, and check that messages to it are allowed.
        pub fn detect() -> ParentSink {
            let Some(window) = web_sys::window() else { return ParentSink::None };
            let Ok(Some(parent)) = window.parent() else { return ParentSink::None };
            if js_sys::Object::is(&parent, &window) {
                return ParentSink::None;
            }
            let Some(origin) = window.location().origin().ok() else { return ParentSink::None };
            // Reading another origin's location throws; that parent gets no messages.
            if parent.location().origin().ok().as_deref() != Some(origin.as_str()) {
                return ParentSink::None;
            }
            ParentSink::Parent { parent, origin }
        }
    }

    impl Sink for ParentSink {
        fn post(&self, message: String) {
            let ParentSink::Parent { parent, origin } = self else { return };
            if let Err(error) = parent.post_message(&JsValue::from_str(&message), origin) {
                log::warn!("photocraft collab: the host message was not posted: {error:?}");
            }
        }
    }
}

#[cfg(all(target_arch = "wasm32", feature = "collab"))]
pub use browser::ParentSink;

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use serde_json::Value;

    use super::{Bridge, PRESENCE, Peer, SESSION_STATE, SessionState, Sink};

    /// A sink that keeps the parsed messages, so a test can read them without a browser.
    struct Recorder(Rc<RefCell<Vec<Value>>>);

    impl Sink for Recorder {
        fn post(&self, message: String) {
            self.0.borrow_mut().push(serde_json::from_str(&message).expect("the bridge posts JSON"));
        }
    }

    fn recorder() -> (Recorder, Rc<RefCell<Vec<Value>>>) {
        let messages = Rc::new(RefCell::new(Vec::new()));
        (Recorder(Rc::clone(&messages)), messages)
    }

    fn peer(name: &str, role: &str) -> Peer {
        Peer { peer: name.to_owned(), role: role.to_owned(), is_self: name == "me" }
    }

    fn kinds(messages: &[Value]) -> Vec<&str> {
        messages.iter().map(|message| message["type"].as_str().unwrap_or_default()).collect()
    }

    #[test]
    fn session_state_reports_connecting_then_online_once() {
        let (sink, messages) = recorder();
        let mut bridge = Bridge::hosted(sink);
        let room = vec![peer("me", "editor"), peer("bob", "viewer")];

        assert!(bridge.state(SessionState::connecting(room.clone())));
        assert!(!bridge.state(SessionState::connecting(room.clone())), "a repeated state is not re-posted");
        assert!(bridge.state(SessionState::online(room.clone())));

        let messages = messages.borrow();
        assert_eq!(kinds(&messages), vec![SESSION_STATE, SESSION_STATE]);
        assert_eq!(messages[0]["status"], "connecting");
        assert_eq!(messages[1]["status"], "online");
        assert_eq!(messages[1]["participants"].as_array().map(Vec::len), Some(2));
        assert!(messages[1].get("error").is_none());
    }

    #[test]
    fn an_error_carries_its_reason_and_clears_on_reconnect() {
        let (sink, messages) = recorder();
        let mut bridge = Bridge::hosted(sink);
        let room = vec![peer("me", "editor")];

        assert!(bridge.state(SessionState::error("the relay refused the base version", room.clone())));
        assert!(bridge.state(SessionState::connecting(room.clone())));
        assert!(!bridge.state(SessionState::connecting(room)), "the reconnect is only reported once");

        let messages = messages.borrow();
        assert_eq!(messages[0]["status"], "error");
        assert_eq!(messages[0]["error"], "the relay refused the base version");
        assert_eq!(messages[1]["status"], "connecting");
        assert!(messages[1].get("error").is_none(), "the previous error does not leak into the reconnect");
    }

    #[test]
    fn presence_follows_joins_leaves_and_roles() {
        let (sink, messages) = recorder();
        let mut bridge = Bridge::hosted(sink);
        let me = peer("me", "editor");

        assert!(bridge.presence(std::slice::from_ref(&me)));
        assert!(!bridge.presence(std::slice::from_ref(&me)), "the same room is not re-posted");
        assert!(bridge.presence(&[me.clone(), peer("bob", "viewer")]));
        assert!(bridge.presence(&[me.clone(), peer("bob", "owner")]), "a role change is a change");
        assert!(bridge.presence(std::slice::from_ref(&me)), "a leave is a change");

        let messages = messages.borrow();
        assert!(messages.iter().all(|message| message["type"] == PRESENCE));
        assert_eq!(messages[1]["participants"].as_array().map(Vec::len), Some(2));
        assert_eq!(messages[2]["participants"][1]["role"], "owner");
        assert_eq!(messages[3]["participants"].as_array().map(Vec::len), Some(1));
    }

    #[test]
    fn a_page_without_a_host_posts_nothing() {
        let (sink, messages) = recorder();
        let mut bridge: Bridge<Recorder> = Bridge::unhosted();

        assert!(!bridge.state(SessionState::online(vec![peer("me", "editor")])));
        assert!(!bridge.presence(&[peer("me", "editor")]));
        assert!(!bridge.state(SessionState::error("no such session", Vec::new())));

        // The recorder the page would have used stays untouched: an unframed page has no sink.
        assert!(messages.borrow().is_empty());
        drop(sink);
    }

    #[test]
    fn messages_carry_only_the_contract_and_never_a_token() {
        let state = SessionState::online(vec![peer("me", "editor")]);
        let message: Value = serde_json::from_str(&state.to_message()).expect("JSON");
        let keys: Vec<&str> = message.as_object().expect("an object").keys().map(String::as_str).collect();
        assert_eq!(keys, vec!["participants", "status", "type"]);
        let person = &message["participants"][0];
        let person_keys: Vec<&str> = person.as_object().expect("an object").keys().map(String::as_str).collect();
        assert_eq!(person_keys, vec!["peer", "role", "self"]);

        let with_error = SessionState::error("reopen the file", Vec::new()).to_message();
        let message: Value = serde_json::from_str(&with_error).expect("JSON");
        assert_eq!(message["error"], "reopen the file");
        assert!(!with_error.contains("token"), "the host-bridge token never rides in a message");
    }
}
