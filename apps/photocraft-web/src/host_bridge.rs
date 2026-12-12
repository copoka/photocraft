//! The outgoing half of the cabinet host bridge (`INTEGRATION.md` §6): the iframe tells the page
//! that embeds it how its collaboration session is doing.
//!
//! - `photocraft:session-state` on every change of the connection's status:
//!   `{"type":"photocraft:session-state","status":"connecting"|"online"|"error",
//!   "participants":[…],"error":"…"?}`. A publication refusal that ends the lane is an `error`
//!   with its reason, so the cabinet can ask for a new session (M96, ADR-0077).
//! - `photocraft:presence` when the room's people change (a join, a leave, a role): the same
//!   `participants` array, without the status.
//! - `photocraft:commit` from the cabinet: `{"type":"photocraft:commit","id":"…"?}` asks the
//!   owner's replica to commit the session's document for the cabinet.
//! - `photocraft:committed` back to the cabinet: `{"type":"photocraft:committed","id":"…"?,
//!   "version":N,"bytes":<size>}` — a receipt. The document bytes never travel in this JSON:
//!   when the server committed, they were written by the relay's sink; when the owner's replica
//!   encoded them, they go through the shared `craft::web_host` save message as a transferred
//!   `ArrayBuffer` (the same `id`), so a large `.pcraft` is not base64-bloated and not copied
//!   twice. A refused commit answers `photocraft:failed` with the `id` and the reason, and the
//!   open file stays open.
//!
//! A participant is `{"peer":"…","role":"owner"|"editor"|"viewer","self":true|false}`: the relay's
//! peer id the app already shows, never the author's address or the host-bridge token (ADR-0008:
//! the token authenticates the cabinet's session and stays out of messages, URLs and logs).
//!
//! The bridge is a plain value over a [`Sink`]: the browser posts to the same-origin parent
//! window, and tests record the messages without a browser. A page without `?host=parent` (or
//! with a parent on another origin, or a build without the `collab` feature) has no bridge, so
//! nothing is posted and the single-user app is unchanged.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use serde_json::{Map, Value};

/// `photocraft:session-state`, app → host.
pub const SESSION_STATE: &str = "photocraft:session-state";

/// `photocraft:presence`, app → host.
pub const PRESENCE: &str = "photocraft:presence";

/// `photocraft:commit`, host → app.
pub const COMMIT: &str = "photocraft:commit";

/// `photocraft:committed`, app → host.
pub const COMMITTED: &str = "photocraft:committed";

/// `photocraft:failed`, app → host: a commit the codec refused, with the request's `id`.
pub const FAILED: &str = "photocraft:failed";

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

/// A `photocraft:commit` from the cabinet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitRequest {
    /// The cabinet's correlation id, echoed in `photocraft:committed`/`photocraft:failed`.
    pub id: Option<String>,
}

impl CommitRequest {
    /// Read one incoming message; `None` unless it is a commit command with a well-formed body.
    ///
    /// The cabinet may post a JSON string or a structured-cloned object (the same value the
    /// shared web-host contract uses); the caller stringifies the object before calling this.
    pub fn parse(text: &str) -> Option<CommitRequest> {
        let value: Value = serde_json::from_str(text).ok()?;
        if value.get("type").and_then(Value::as_str) != Some(COMMIT) {
            return None;
        }
        let id = match value.get("id") {
            None | Some(Value::Null) => None,
            Some(Value::String(id)) if !id.trim().is_empty() && id.len() <= 256 => Some(id.clone()),
            Some(_) => return None,
        };
        Some(CommitRequest { id })
    }
}

/// The commit commands the cabinet sent and the frame loop has not handled yet.
///
/// The queue is cloned into the browser's `message` listener; the lane pops one request per
/// attempt. A page without a host never receives a request, so the queue stays empty.
#[derive(Clone, Default)]
pub struct CommandQueue {
    inner: Rc<RefCell<VecDeque<CommitRequest>>>,
}

impl CommandQueue {
    /// Remember one request. A stalled frame loop is bounded: the oldest request is dropped once
    /// the queue is full rather than growing without limit.
    pub fn push(&self, request: CommitRequest) {
        let mut queue = self.inner.borrow_mut();
        if queue.len() >= MAX_PENDING_COMMITS {
            queue.pop_front();
        }
        queue.push_back(request);
    }

    /// The next request, oldest first.
    pub fn pop(&self) -> Option<CommitRequest> {
        self.inner.borrow_mut().pop_front()
    }

    /// Put a request back at the front because the lane cannot commit yet.
    #[cfg(test)]
    pub fn unpop(&self, request: CommitRequest) {
        self.inner.borrow_mut().push_front(request);
    }

    /// How many requests wait.
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.inner.borrow().len()
    }
}

/// A page that does not drain its commands must not grow the queue forever.
const MAX_PENDING_COMMITS: usize = 8;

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

/// Where a commit's bytes go when the owner's replica had to encode them.
///
/// The shared `craft::web_host` contract hands the parent page a `save` message whose `bytes` is
/// a transferred `ArrayBuffer` — the browser moves the buffer instead of copying it or base64
/// wrapping it in this bridge's JSON. The cabinet correlates it with its commit request by the
/// same `id`. Tests substitute a recorder; a page without a host has no sink and the lane refuses
/// the owner-side commit instead of dropping the file.
pub trait SaveSink {
    /// Hand the bytes to the host as its save message, correlated by `id`.
    fn save(&self, name: &str, bytes: &[u8], id: Option<&str>) -> Result<(), String>;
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

    /// Answer a `photocraft:commit` with the receipt: `photocraft:committed`.
    ///
    /// `bytes` is the size the sink or the codec produced, not the document: the bytes travel
    /// through the shared save message as a transferred `ArrayBuffer` (or stay in the server's
    /// sink), so this receipt does not repeat them as base64.
    pub fn committed(&self, id: Option<&str>, version: u64, bytes: u64) -> bool {
        if self.sink.is_none() {
            return false;
        }
        let mut fields = vec![("version", Value::from(version)), ("bytes", Value::from(bytes))];
        if let Some(id) = id {
            fields.push(("id", Value::String(id.to_owned())));
        }
        self.post(message(COMMITTED, &fields))
    }

    /// Answer a `photocraft:commit` the codec refused: `photocraft:failed` with the request id.
    ///
    /// A refusal is not a lost connection: the replica stays joined, the file stays open, and the
    /// cabinet can ask again once the host can encode the document.
    pub fn commit_failed(&self, id: Option<&str>, error: impl Into<String>) -> bool {
        if self.sink.is_none() {
            return false;
        }
        let mut fields = vec![("error", Value::String(error.into()))];
        if let Some(id) = id {
            fields.push(("id", Value::String(id.to_owned())));
        }
        self.post(message(FAILED, &fields))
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
    use wasm_bindgen::closure::Closure;
    use wasm_bindgen::{JsCast, JsValue};
    use web_sys::js_sys;

    use super::{CommandQueue, CommitRequest, Sink};

    /// The parent window this page may post to.
    #[derive(Clone)]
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

        /// Hear the cabinet's `photocraft:commit` commands on this page's window.
        ///
        /// Only the same-origin parent is heard, matching [`Sink::post`]'s direction: a page
        /// without a host installs nothing. The listener lives as long as the page.
        pub fn listen(&self, commands: CommandQueue) {
            let ParentSink::Parent { parent, origin } = self else { return };
            let (parent, origin) = (parent.clone(), origin.clone());
            let on_message = Closure::<dyn Fn(web_sys::MessageEvent)>::new(move |event: web_sys::MessageEvent| {
                if event.origin() != origin || !event.source().is_some_and(|source| js_sys::Object::is(&source, &parent)) {
                    return;
                }
                let data = event.data();
                let text = match data.as_string() {
                    Some(text) => text,
                    None => match js_sys::JSON::stringify(&data) {
                        Ok(text) => text.as_string().unwrap_or_default(),
                        Err(_) => return,
                    },
                };
                if let Some(request) = CommitRequest::parse(&text) {
                    commands.push(request);
                }
            });
            let Some(window) = web_sys::window() else { return };
            if window.add_event_listener_with_callback("message", on_message.as_ref().unchecked_ref()).is_ok() {
                on_message.forget();
            }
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

    /// The shared `craft::web_host` save, as a [`super::SaveSink`].
    ///
    /// The bytes go as a transferred `ArrayBuffer`: the browser moves the buffer to the parent
    /// instead of copying it, and this bridge never base64-wraps a whole `.pcraft`. The `id` is
    /// the cabinet's commit correlation id, so the save answers that request.
    #[derive(Clone)]
    pub struct HostSave(craft::web_host::web::Host);

    impl HostSave {
        /// Wrap the page's host connection.
        pub fn new(host: craft::web_host::web::Host) -> HostSave {
            HostSave(host)
        }
    }

    impl super::SaveSink for HostSave {
        fn save(&self, name: &str, bytes: &[u8], id: Option<&str>) -> Result<(), String> {
            self.0.post_save(name, bytes, id, false)
        }
    }
}

#[cfg(all(target_arch = "wasm32", feature = "collab"))]
pub use browser::{HostSave, ParentSink};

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

#[cfg(test)]
mod commit_tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use serde_json::Value;

    use super::{Bridge, COMMITTED, CommandQueue, CommitRequest, FAILED, SaveSink, Sink};

    struct Recorder(Rc<RefCell<Vec<Value>>>);

    impl Sink for Recorder {
        fn post(&self, message: String) {
            self.0.borrow_mut().push(serde_json::from_str(&message).expect("the bridge posts JSON"));
        }
    }

    /// A [`SaveSink`] the test reads without a browser; the production one posts a transferred
    /// `ArrayBuffer` through `craft::web_host`.
    type SaveRecord = (String, Vec<u8>, Option<String>);
    struct SaveRecorder(Rc<RefCell<Vec<SaveRecord>>>);

    impl SaveSink for SaveRecorder {
        fn save(&self, name: &str, bytes: &[u8], id: Option<&str>) -> Result<(), String> {
            self.0.borrow_mut().push((name.to_owned(), bytes.to_vec(), id.map(str::to_owned)));
            Ok(())
        }
    }

    fn recorder() -> (Recorder, Rc<RefCell<Vec<Value>>>) {
        let messages = Rc::new(RefCell::new(Vec::new()));
        (Recorder(Rc::clone(&messages)), messages)
    }

    #[test]
    fn a_commit_command_carries_its_correlation_id() {
        let command = CommitRequest::parse(r#"{"type":"photocraft:commit","id":"save-7"}"#).expect("a commit");
        assert_eq!(command.id.as_deref(), Some("save-7"));
        let bare = CommitRequest::parse(r#"{"type":"photocraft:commit"}"#).expect("an id is optional");
        assert_eq!(bare.id, None);
        assert!(CommitRequest::parse(r#"{"type":"photocraft:commit","id":7}"#).is_none(), "an id is a string");
        assert!(CommitRequest::parse(r#"{"type":"photocraft:presence"}"#).is_none(), "a different message is not a command");
        assert!(CommitRequest::parse("not json").is_none());
    }

    #[test]
    fn the_command_queue_keeps_the_oldest_requests_bounded() {
        let queue = CommandQueue::default();
        for id in 0..12 {
            queue.push(CommitRequest { id: Some(id.to_string()) });
        }
        assert_eq!(queue.len(), 8, "a stalled page does not grow the queue without limit");
        assert_eq!(queue.pop().and_then(|request| request.id).as_deref(), Some("4"));
        queue.unpop(CommitRequest { id: Some("first".to_owned()) });
        assert_eq!(queue.pop().and_then(|request| request.id).as_deref(), Some("first"));
    }

    #[test]
    fn committed_carries_the_version_and_the_size_as_a_receipt() {
        let (sink, messages) = recorder();
        let bridge = Bridge::hosted(sink);
        assert!(bridge.committed(Some("save-7"), 12, 4096));

        let messages = messages.borrow();
        assert_eq!(messages[0]["type"], COMMITTED);
        assert_eq!(messages[0]["version"], 12);
        assert_eq!(messages[0]["bytes"], 4096, "a size, not the document");
        assert_eq!(messages[0]["id"], "save-7");
        assert_eq!(messages[0].as_object().expect("an object").len(), 4, "no token and no document name ride along");

        // The owner-side fallback hands the bytes to the shared save message, correlated by the
        // same id; the JSON receipt above never carries them.
        let saved = Rc::new(RefCell::new(Vec::new()));
        let save = SaveRecorder(Rc::clone(&saved));
        assert!(save.save("photocraft.pcraft", b".pcraft bytes", Some("save-7")).is_ok());
        let saved = saved.borrow();
        assert_eq!(saved[0].0, "photocraft.pcraft");
        assert_eq!(saved[0].1, b".pcraft bytes");
        assert_eq!(saved[0].2.as_deref(), Some("save-7"));
    }

    #[test]
    fn a_refused_commit_reports_the_reason_with_the_id() {
        let (sink, messages) = recorder();
        let bridge = Bridge::hosted(sink);
        assert!(bridge.commit_failed(Some("save-7"), "Unsupported: no document codec"));

        let messages = messages.borrow();
        assert_eq!(messages[0]["type"], FAILED);
        assert_eq!(messages[0]["id"], "save-7");
        assert!(messages[0]["error"].as_str().unwrap_or_default().contains("Unsupported"));
    }

    #[test]
    fn an_unhosted_page_posts_no_commit_answer() {
        let (sink, messages) = recorder();
        let bridge: Bridge<Recorder> = Bridge::unhosted();
        assert!(!bridge.committed(None, 1, 11));
        assert!(!bridge.commit_failed(None, "no codec"));
        assert!(messages.borrow().is_empty());
        drop(sink);
    }
}
