//! The collaboration half of the browser page: the query contract and, on wasm32 with
//! `--features collab`, the frame-loop lane over the adapter's browser transport.
//!
//! The cabinet embeds the page as `?host=parent&room=<room>&author=<email>`. The room names the
//! relay, the author is the identity the cabinet authenticated; the relay URL is the cabinet's
//! own `wss://` endpoint unless `wsUrl=` (or `relay=`/`ws=`) names one, which keeps local
//! development and the conformance example on a plain `ws://` host. Host-bridge §6 also supplies
//! `session` (`sessionId`), which rides in the socket URL, and `token`, which never travels in
//! the URL or a log (ADR-0008): the cabinet terminates TLS and checks identity.
//!
//! A build without the feature refuses the parameters instead of half-enabling collaboration:
//! the query parser is compiled for tests on the host too, but the lane, its dependency and its
//! `web-sys` features exist only in a `collab` build. A single-user build carries none of them.
//!
//! The lane is deliberately a *view* of the replica: [`BrowserSession`] owns the authoritative
//! document, the engine keeps showing it, and an edit that came from the engine is diffed by the
//! observer and submitted. Deliveries are applied only once the local queue is empty, so an
//! unsent local edit is never overwritten by a remote one; the relay's answer for the queued
//! operation follows and carries both. Ctrl/Cmd+Z and Ctrl/Cmd+Y are taken from the engine and
//! step this author's per-user journal (`BrowserSession::undo`/`redo`) as new operations; the
//! lane's state, role and room size go into the page's existing status bar.

use photocraft_collab_adapter::PresenceRect;

/// The document-space presence rectangle as the screen rectangle the canvas shows: used by the
/// overlay to place another peer's selection and viewport on the canvas the page is drawing.
fn screen_rect(view: &craft::behavior::CanvasView, rect: PresenceRect) -> egui::Rect {
    let rect = craft::behavior::kurbo::Rect::new(f64::from(rect.x), f64::from(rect.y), f64::from(rect.right()), f64::from(rect.bottom()));
    egui::Rect::from_points(&view.quad(rect))
}

/// The collaboration parameters of the page's query string.
///
/// `Debug` is written by hand below: the host-bridge's `token` must never reach a log line.
#[derive(Clone, PartialEq, Eq)]
pub struct SessionQuery {
    /// The relay's room name; URL-safe so it can be a path segment.
    pub room: String,
    /// The cabinet's session id (`session`/`sessionId`), when the host-bridge supplied one.
    pub session: Option<String>,
    /// The host-bridge token. It authenticates the cabinet's session, so it is never logged and
    /// never put in a socket URL; the cabinet terminates TLS and checks identity.
    pub token: Option<String>,
    /// The author as the cabinet named it (an email, usually): shown, not sent.
    pub author: String,
    /// The peer id the relay's host accepts: ASCII letters, digits, `-`, `_`, at most 64 bytes.
    pub peer: String,
    /// A stable actor id for this author's undo log, derived from the author string.
    pub actor: u64,
    /// An explicit relay base URL (`ws://`/`wss://`, `wsUrl`), for the cabinet and conformance.
    pub relay: Option<String>,
    /// The page claims to be a viewer (`role=viewer`). A claim, not an authority: the cabinet's
    /// signed ticket names the real role, and the relay answers the join with it.
    pub viewer: bool,
    /// The page claims the cabinet named this peer the document's owner (`role=owner`). The
    /// relay grants a commit only from the role in the ticket, so a claim cannot promote a page.
    pub owner: bool,
}

impl std::fmt::Debug for SessionQuery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionQuery")
            .field("room", &self.room)
            .field("session", &self.session)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("author", &self.author)
            .field("peer", &self.peer)
            .field("actor", &self.actor)
            .field("relay", &self.relay)
            .field("viewer", &self.viewer)
            .field("owner", &self.owner)
            .finish()
    }
}

impl SessionQuery {
    /// Parse `?host=parent&room=…&author=…[&relay=…|&ws=…][&role=viewer|owner]`.
    ///
    /// Returns `None` unless the page is an embedded cabinet page with a room and an author, so
    /// an ordinary single-user URL is never treated as a session. `role=` is only the **claim** the
    /// replica sends with its join (`owner` asks for a commit too, `viewer` reads only, anything
    /// else edits): the cabinet's ticket carries the role it granted, the relay answers the join
    /// with that role, and the lane gates on the answer — so an edited URL is not a promotion.
    pub fn parse(query: &str) -> Option<SessionQuery> {
        let mut host = None;
        let mut room = None;
        let mut session = None;
        let mut token = None;
        let mut author = None;
        let mut relay = None;
        let mut role = None;
        for pair in query.trim_start_matches('?').split('&').filter(|pair| !pair.is_empty()) {
            let (name, value) = pair.split_once('=')?;
            let value = decode(value);
            match name {
                "host" => host = Some(value),
                "room" => room = Some(value),
                // Host-bridge §6: `session`/`sessionId` names the cabinet's session; `wsUrl`
                // is its relay (falling back to the cabinet's `/collab/<room>/session`).
                "session" | "sessionId" | "session_id" => session = Some(value),
                "token" => token = Some(value),
                "author" => author = Some(value),
                "wsUrl" | "ws_url" | "wsurl" | "relay" | "ws" => relay = Some(value),
                "role" => role = Some(value),
                _ => {}
            }
        }
        if host.as_deref() != Some("parent") {
            return None;
        }
        // A cabinet page may name only the session; the room is the same id then.
        let room = match room {
            Some(room) if valid_room(&room) => Some(room),
            Some(_) => None,
            None => session.as_deref().filter(|session| valid_room(session)).map(str::to_owned),
        }?;
        let session = session.filter(|session| valid_session(session));
        let token = token.filter(|token| !token.trim().is_empty());
        let author = author.filter(|author| !author.trim().is_empty())?;
        let relay = relay.filter(|relay| relay.starts_with("ws://") || relay.starts_with("wss://"));
        let peer = peer_of(&author);
        let viewer = role.as_deref() == Some("viewer");
        let owner = role.as_deref() == Some("owner");
        Some(SessionQuery { room, session, token, author: author.clone(), peer, actor: stable_actor(&author), relay, viewer, owner })
    }

    /// The WebSocket URL this page dials.
    ///
    /// The cabinet's `wsUrl` (or an explicit `relay=`/`ws=`) is used as the base and gets the
    /// peer appended when it names none. Otherwise the cabinet's endpoint is
    /// `wss://<page host>/collab/<room>/session?peer=…` (`ws://` on a plain-HTTP development
    /// page). A host-bridge `session` rides along as `session=`; the `token` never does
    /// (ADR-0008): the cabinet terminates TLS and checks identity.
    pub fn relay_url(&self, page_scheme: &str, page_host: &str) -> Option<String> {
        if page_host.is_empty() {
            return None;
        }
        if let Some(base) = &self.relay {
            let mut url = base.replace("{room}", &self.room).replace("{peer}", &self.peer);
            append_query(&mut url, "peer", &self.peer);
            if let Some(session) = &self.session {
                append_query(&mut url, "session", session);
            }
            return Some(url);
        }
        let scheme = if page_scheme == "https:" || page_scheme == "wss:" { "wss" } else { "ws" };
        let mut url = format!("{scheme}://{page_host}/collab/{}/session?peer={}", self.room, self.peer);
        if let Some(session) = &self.session {
            append_query(&mut url, "session", session);
        }
        Some(url)
    }
}

/// Append `name=value` unless the URL already names it.
fn append_query(url: &mut String, name: &str, value: &str) {
    if url.contains(&format!("{name}=")) {
        return;
    }
    url.push(if url.contains('?') { '&' } else { '?' });
    url.push_str(name);
    url.push('=');
    url.push_str(value);
}

/// The room must be one URL path segment, so a query cannot redirect the socket.
fn valid_room(room: &str) -> bool {
    !room.is_empty() && room.len() <= 128 && room.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

/// A cabinet session id: one query value, never a URL path, so it may also carry `:` and `~`.
fn valid_session(session: &str) -> bool {
    !session.is_empty() && session.len() <= 256 && session.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':' | b'~'))
}

/// Decode `%XX` (and `+` as a space) in a query value. Malformed escapes stay as they are.
fn decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                (Some(hi), Some(lo)) => {
                    out.push(hi << 4 | lo);
                    i += 3;
                }
                _ => {
                    out.push(bytes[i]);
                    i += 1;
                }
            },
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// A relay peer name from an author: the accepted alphabet, truncated, with a short hash so two
/// addresses that sanitise alike do not share a peer id.
fn peer_of(author: &str) -> String {
    let mut prefix: String = author.chars().take(40).map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect();
    if prefix.is_empty() {
        prefix = "peer".to_owned();
    }
    let hash = fnv1a(author.as_bytes());
    format!("{prefix}-{hash:08x}")
}

/// A stable nonzero actor id for an author (the adapter's `Actor(0)` is reserved/unnamed).
fn stable_actor(author: &str) -> u64 {
    let id = fnv1a(author.as_bytes());
    if id == 0 { 1 } else { id }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// The per-user history command a key press asks for in a joined room.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryCommand {
    /// Edit › Undo as the keyboard spells it: Ctrl/Cmd+Z.
    Undo,
    /// Edit › Redo: Ctrl/Cmd+Y or Ctrl/Cmd+Shift+Z.
    Redo,
}

/// Map the standard undo/redo keys. `None` leaves the event for the engine and for text fields.
pub fn history_command(key: egui::Key, modifiers: egui::Modifiers) -> Option<HistoryCommand> {
    if !modifiers.command || modifiers.alt {
        return None;
    }
    match key {
        egui::Key::Z if modifiers.shift => Some(HistoryCommand::Redo),
        egui::Key::Z => Some(HistoryCommand::Undo),
        egui::Key::Y if !modifiers.shift => Some(HistoryCommand::Redo),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------
// The frame-loop lane (wasm32 with `--features collab`).

#[cfg(all(target_arch = "wasm32", feature = "collab"))]
mod lane {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, PoisonError};
    // `web_time` is `std::time` on native and the browser's performance clock on wasm32: the
    // standard `Instant::now` panics ("time not implemented on this platform") in the browser.
    use web_time::{Duration, Instant};

    use photocraft_doc::{DocId, Document};
    use photocraft_engine::Session;
    use photocraft_ui_egui::i18n;

    use photocraft_collab_adapter::{
        Actor, BrowserEvent, BrowserSession, BrowserSocket, ChangeSet, Participant, ParticipantsPanel, Presence, PresenceRect, Refusal, RefusalCode, Role,
        WebSocketEvent, WebSocketLink, diff,
    };

    use super::{HistoryCommand, SessionQuery, screen_rect};
    use crate::host_bridge::{Bridge, CommandQueue, CommitRequest, ParentSink, Peer, SaveSink, SessionState};

    /// What the lane tells the page about its connection.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum LinkState {
        /// The socket is up and the lane waits for the page to open a document.
        WaitingForDocument,
        /// The browser socket is connecting (or reconnecting).
        Connecting,
        /// The join request is in flight.
        Joining,
        /// The replica is joined and syncing.
        Live,
        /// The socket closed; a reconnect is scheduled.
        Reconnecting,
        /// The relay refused the tail; the page must reopen the file.
        ReloadRequired,
        /// The lane stopped; the text says why.
        Unavailable(String),
    }

    impl LinkState {
        /// An English label; the UI passes it through [`i18n::t`].
        pub fn label(&self) -> &str {
            match self {
                LinkState::WaitingForDocument => "Waiting for a document",
                LinkState::Connecting => "Connecting",
                LinkState::Joining => "Joining",
                LinkState::Live => "Live",
                LinkState::Reconnecting => "Reconnecting",
                LinkState::ReloadRequired => "Reopen the file to rejoin",
                LinkState::Unavailable(reason) => reason,
            }
        }
    }

    /// The edits the engine made since the lane joined, bounded so a stalled socket cannot grow
    /// without limit. The observer writes; the lane reads.
    pub struct EditQueue {
        bound: AtomicU64,
        suppress: AtomicBool,
        pending: Mutex<VecDeque<(String, ChangeSet)>>,
    }

    /// A hung socket must not turn every brush stroke into an unbounded queue; the oldest edit is
    /// dropped (and the page shows the lane as behind) once this many wait.
    const MAX_PENDING_EDITS: usize = 64;

    impl EditQueue {
        pub fn new() -> EditQueue {
            EditQueue { bound: AtomicU64::new(0), suppress: AtomicBool::new(false), pending: Mutex::new(VecDeque::new()) }
        }

        fn bind(&self, doc: DocId) {
            self.bound.store(doc.0, Ordering::SeqCst);
        }

        fn unbind(&self) {
            self.bound.store(0, Ordering::SeqCst);
        }

        /// The engine observer: diff the pair and queue its delta for this document.
        fn observe(&self, label: &str, before: &Document, after: &Document) {
            if self.suppress.load(Ordering::SeqCst) || before.id.0 != self.bound.load(Ordering::SeqCst) {
                return;
            }
            let Ok(changes) = diff(before, after) else {
                log::warn!("photocraft collab: the edit {label:?} could not be diffed");
                return;
            };
            if changes.is_empty() {
                return;
            }
            let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            if pending.len() >= MAX_PENDING_EDITS {
                pending.pop_front();
                log::warn!("photocraft collab: dropped the oldest unsent edit; the socket is behind");
            }
            pending.push_back((label.to_owned(), changes));
        }

        fn pop(&self) -> Option<(String, ChangeSet)> {
            self.pending.lock().unwrap_or_else(PoisonError::into_inner).pop_front()
        }

        fn unpop(&self, edit: (String, ChangeSet)) {
            self.pending.lock().unwrap_or_else(PoisonError::into_inner).push_front(edit);
        }

        fn is_empty(&self) -> bool {
            self.pending.lock().unwrap_or_else(PoisonError::into_inner).is_empty()
        }

        fn suppress_while(&self, f: impl FnOnce()) {
            self.suppress.store(true, Ordering::SeqCst);
            f();
            self.suppress.store(false, Ordering::SeqCst);
        }
    }

    /// One joined room over the page's socket.
    pub struct Lane {
        query: SessionQuery,
        relay: String,
        link: WebSocketLink,
        /// The socket not yet handed to [`BrowserSession`] (before `onopen`, or before a document
        /// exists).
        socket: Option<BrowserSocket>,
        session: Option<BrowserSession>,
        queue: Arc<EditQueue>,
        panel: ParticipantsPanel,
        state: LinkState,
        joined: bool,
        socket_open: bool,
        bound: Option<DocId>,
        /// The submitted edit the relay has not answered yet, kept so a stale base can requeue it.
        inflight: Option<(String, ChangeSet)>,
        /// The last position the relay accepted, so an unchanged view costs no request.
        last_presence: Option<Presence>,
        /// The earliest time the next cursor/viewport/selection move may be published.
        next_presence: Instant,
        /// What the page's canvas shows now: the selection's bounds, the visible document
        /// rectangle and the pointer. Updated by [`Lane::observe_view`] every frame.
        local_selection: Option<PresenceRect>,
        local_viewport: Option<PresenceRect>,
        local_cursor: Option<(f32, f32)>,
        next_poll: Instant,
        reconnects: u8,
        /// The socket closed (or a request lost it); a reconnect starts once no request is in
        /// flight.
        reconnect_pending: bool,
        /// A step's authoritative document changed and should be shown once the queue drains.
        dirty: bool,
        /// The cabinet's outgoing half: `session-state` and `presence` to the embedding page.
        bridge: Bridge<ParentSink>,
        /// The cabinet's incoming half: `photocraft:commit` requests from the parent.
        commands: CommandQueue,
        /// A commit the lane could not start yet because an edit or a request is in flight, or
        /// one the relay is committing.
        pending_commit: Option<PendingCommit>,
        /// Where an owner-side commit hands the bytes when the relay has no sink of its own.
        save: Option<Box<dyn SaveSink>>,
    }

    /// One `photocraft:commit` the cabinet asked for, and how far it got.
    enum PendingCommit {
        /// The lane waits for the local queue to drain and the replica to be idle.
        Waiting(CommitRequest),
        /// The relay is serialising its authoritative document; the receipt comes through
        /// [`BrowserSession::step`]. A refusal the server answers (no sink) falls back to the
        /// owner's codec.
        Server(CommitRequest),
    }

    /// The name the owner-side fallback saves the document under. The cabinet keys the file by its
    /// session, so the name is cosmetic; it only has to be stable.
    const COMMIT_FILE_NAME: &str = "photocraft.pcraft";

    /// A reconnect budget per page load; beyond it the page reports the error and stops dialling.
    const MAX_RECONNECTS: u8 = 3;
    /// How often a joined replica asks for remote deliveries when it has nothing to send.
    const POLL: Duration = Duration::from_millis(250);
    /// ADR-0006 caps presence at 10 Hz. The lane coalesces cursor, selection and viewport into
    /// one entry and sends at most one per interval; a layer change goes at once.
    const PRESENCE_INTERVAL: Duration = Duration::from_millis(100);

    /// One colour per peer, stable across frames and between the two pages: the room shows the
    /// same person in the same colour without exchanging a colour in presence.
    fn peer_color(peer: &str) -> egui::Color32 {
        const COLORS: [egui::Color32; 6] = [
            egui::Color32::from_rgb(230, 90, 90),
            egui::Color32::from_rgb(80, 170, 230),
            egui::Color32::from_rgb(90, 200, 120),
            egui::Color32::from_rgb(230, 170, 70),
            egui::Color32::from_rgb(180, 110, 230),
            egui::Color32::from_rgb(80, 210, 200),
        ];
        let mut hash = 0u32;
        for byte in peer.bytes() {
            hash = hash.wrapping_mul(31).wrapping_add(u32::from(byte));
        }
        COLORS[(hash as usize) % COLORS.len()]
    }

    /// The contract's spelling of a relay role.
    fn role_name(role: Role) -> &'static str {
        match role {
            Role::Owner => "owner",
            Role::Editor => "editor",
            Role::Viewer => "viewer",
        }
    }

    impl Lane {
        /// Dial the relay and register the engine observer. The join itself waits for the socket's
        /// `onopen` and for a document. `save` is the cabinet's shared save message, used only when
        /// the relay has no commit sink and the owner's replica must encode the document itself.
        pub fn start(query: SessionQuery, relay: String, engine: &mut Session, save: Option<Box<dyn SaveSink>>) -> Result<Lane, String> {
            let (link, socket) = WebSocketLink::connect(&relay).map_err(|error| error.to_string())?;
            let queue = Arc::new(EditQueue::new());
            let observed = Arc::clone(&queue);
            engine.add_edit_observer(Arc::new(move |label, before, after| observed.observe(label, before, after)));
            let sink = ParentSink::detect();
            let commands = CommandQueue::default();
            sink.listen(commands.clone());
            Ok(Lane {
                panel: ParticipantsPanel::new(query.peer.clone()),
                query,
                relay,
                link,
                socket: Some(socket),
                session: None,
                queue,
                state: LinkState::Connecting,
                joined: false,
                socket_open: false,
                bound: None,
                inflight: None,
                last_presence: None,
                next_presence: Instant::now(),
                local_selection: None,
                local_viewport: None,
                local_cursor: None,
                next_poll: Instant::now() + POLL,
                reconnects: 0,
                reconnect_pending: false,
                dirty: false,
                bridge: Bridge::hosted(sink),
                commands,
                pending_commit: None,
                save,
            })
        }

        /// The existing status bar's live-session segment: state, role and the room's size.
        pub fn status_text(&self) -> String {
            let role = match self.role() {
                Role::Owner => i18n::t("Owner"),
                Role::Editor => i18n::t("Editor"),
                Role::Viewer => i18n::t("Viewer"),
            };
            match &self.state {
                LinkState::Live => {
                    let count = self.panel.len().to_string();
                    let live = i18n::fmt(i18n::t("Live, {count} in the room"), &[("count", &count)]);
                    format!("{} · {live} · {role}", i18n::t("Collaboration"))
                }
                other => format!("{} · {} · {role}", i18n::t("Collaboration"), i18n::t(other.label())),
            }
        }

        /// Tell the lane what the active canvas shows: the selection's bounds, the visible
        /// document rectangle and the pointer. The lane coalesces them into one presence entry
        /// and publishes at most every [`PRESENCE_INTERVAL`] (ADR-0006), so a mouse move cannot
        /// fill the socket.
        pub fn observe_view(&mut self, selection: Option<PresenceRect>, viewport: Option<PresenceRect>, cursor: Option<(f32, f32)>) {
            self.local_selection = selection;
            self.local_viewport = viewport;
            self.local_cursor = cursor;
        }

        /// Draw other peers' viewports, selections and cursors over the active canvas. Presence
        /// is ephemeral: this is a view of the board, painted every frame, and it changes nothing
        /// in the document.
        pub fn paint_presence(&self, ctx: &egui::Context, view: &craft::behavior::CanvasView) {
            let others: Vec<Participant> = self.panel.rows().into_iter().filter(|row| !row.is_self).collect();
            if others.is_empty() {
                return;
            }
            let painter =
                ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("photocraft-collab-presence"))).with_clip_rect(view.rect);
            for peer in &others {
                let color = peer_color(&peer.peer);
                if let Some(viewport) = peer.viewport {
                    let rect = screen_rect(view, viewport);
                    painter.rect_stroke(rect, 0.0, egui::Stroke::new(1.0, color.gamma_multiply(0.5)), egui::StrokeKind::Inside);
                }
                if let Some(selection) = peer.selection {
                    let rect = screen_rect(view, selection);
                    painter.rect_stroke(rect, 0.0, egui::Stroke::new(1.5, color), egui::StrokeKind::Inside);
                }
                if let Some((x, y)) = peer.cursor {
                    let at = view.to_screen(craft::behavior::kurbo::Point::new(f64::from(x), f64::from(y)));
                    painter.circle_filled(at, 3.5, color);
                    painter.text(at + egui::vec2(8.0, 4.0), egui::Align2::LEFT_TOP, &peer.peer, egui::FontId::proportional(12.0), color);
                } else if let Some(selection) = peer.selection {
                    let rect = screen_rect(view, selection);
                    painter.text(rect.left_top(), egui::Align2::LEFT_BOTTOM, &peer.peer, egui::FontId::proportional(12.0), color);
                }
            }
        }

        /// The relay's role for this peer once joined, the query's claim before that.
        fn role(&self) -> Role {
            self.session.as_ref().map(BrowserSession::role).unwrap_or(if self.query.viewer {
                Role::Viewer
            } else if self.query.owner {
                Role::Owner
            } else {
                Role::Editor
            })
        }

        /// Whether the undo keys belong to this lane: a page that joined a room routes them to the
        /// adapter's per-user history instead of the engine's global one.
        pub fn handles_history(&self) -> bool {
            self.session.is_some()
        }

        /// Step this author's own history as a new operation. The relay applies the inverse; the
        /// engine sees the authoritative document through the same delivery path as any remote edit.
        pub fn history(&mut self, command: HistoryCommand) {
            if !self.joined || !self.queue.is_empty() || self.inflight.is_some() {
                return;
            }
            let result = {
                let Some(session) = &mut self.session else { return };
                if !session.is_idle() || !session.role().may_edit() {
                    return;
                }
                let (can, result) = match command {
                    HistoryCommand::Undo => (session.can_undo(), session.undo()),
                    HistoryCommand::Redo => (session.can_redo(), session.redo()),
                };
                if !can {
                    return;
                }
                result
            };
            match result {
                Ok(_) => {}
                // An empty stack is not a reason to stop the session, and a conflict is the
                // adapter's per-user refusal: report it and let the next sync settle the replica.
                Err(refusal) if matches!(refusal.code, RefusalCode::Conflict | RefusalCode::BadRequest) => {
                    log::info!("photocraft collab: {command:?} refused: {refusal}");
                    if let Some(session) = &mut self.session {
                        let _ = session.sync();
                    }
                }
                Err(refusal) => self.refused(refusal),
            }
        }

        /// One frame loop pass: socket callbacks to the replica, its frames to the socket, then the
        /// replica's answer to the engine.
        pub fn pump(&mut self, ctx: &egui::Context, engine: &mut Session, editor_active: bool) {
            self.drain_events(ctx);
            self.join_when_ready(engine);
            self.send_frames(ctx);
            self.step();
            if self.reconnect_pending && self.session.as_ref().is_none_or(BrowserSession::is_idle) {
                self.reconnect_pending = false;
                self.lost(ctx);
            }
            self.submit(engine);
            self.poll_remote();
            self.show(engine, editor_active);
            self.handle_commits();
            self.report_host();
            ctx.request_repaint_after(Duration::from_millis(50));
        }

        fn drain_events(&mut self, ctx: &egui::Context) {
            while let Some(event) = self.link.poll_event() {
                match event {
                    WebSocketEvent::Opened => {
                        self.socket_open = true;
                        self.open_handshake();
                    }
                    WebSocketEvent::Message(bytes) => {
                        if let Some(session) = &mut self.session {
                            session.on_message(&bytes);
                        }
                    }
                    WebSocketEvent::Closed { .. } | WebSocketEvent::Failed(_) => {
                        self.socket_open = false;
                        if let Some(session) = &mut self.session {
                            session.on_close();
                            self.reconnect_pending = true;
                        } else {
                            self.lost(ctx);
                        }
                    }
                }
            }
        }

        /// The first `onopen` (or a reopened one) hands the socket to the replica when it exists,
        /// or leaves it for [`Self::join_when_ready`] when a document has not opened yet.
        fn open_handshake(&mut self) {
            if let Some(session) = &mut self.session {
                if let Some(socket) = self.socket.take() {
                    session.on_open();
                    match session.reopen(socket) {
                        Ok(_) => self.state = LinkState::Joining,
                        Err(refusal) => self.refused(refusal),
                    }
                }
            } else if self.socket.is_some() {
                self.state = LinkState::WaitingForDocument;
            }
        }

        /// Join once the document exists. The socket itself opened earlier; the join request is
        /// sent now, so a page that starts on its home screen joins when the file appears.
        fn join_when_ready(&mut self, engine: &mut Session) {
            if self.session.is_some() || !self.socket_open || !matches!(self.state, LinkState::WaitingForDocument | LinkState::Connecting) {
                return;
            }
            let Some(st) = engine.active() else { return };
            let Some(socket) = self.socket.take() else { return };
            let doc = (**st.doc()).clone();
            // The claim the join carries. It is not authority: the relay holds the role from the
            // cabinet's ticket and answers with it, and the session adopts the answer.
            let claim = if self.query.viewer {
                Role::Viewer
            } else if self.query.owner {
                Role::Owner
            } else {
                Role::Editor
            };
            match BrowserSession::join_from(doc, &self.query.peer, Actor(self.query.actor), claim, 200, socket, 0) {
                Ok(session) => {
                    self.bound = Some(session.doc.id);
                    self.queue.bind(session.doc.id);
                    self.state = LinkState::Joining;
                    // The host codec carries structural steps and a join from the relay's
                    // document; the owner's commit also writes the replica's document through
                    // it. Without the feature there is no adapter and no lane at all.
                    self.session = Some(session.with_codec(Box::new(photocraft_io::collab_codec::FormatCodec)));
                }
                Err(refusal) => self.refused(refusal),
            }
        }

        fn lost(&mut self, ctx: &egui::Context) {
            self.inflight = None;
            self.last_presence = None;
            if self.reconnects >= MAX_RECONNECTS {
                self.state = LinkState::Unavailable(i18n::t("The connection was lost").to_owned());
                return;
            }
            self.state = LinkState::Reconnecting;
            match WebSocketLink::connect(&self.relay) {
                Ok((link, socket)) => {
                    self.reconnects += 1;
                    self.link = link;
                    self.socket = Some(socket);
                    self.socket_open = false;
                    self.state = LinkState::Connecting;
                    ctx.request_repaint();
                }
                Err(error) => {
                    self.reconnects = MAX_RECONNECTS;
                    self.state = LinkState::Unavailable(error.to_string());
                }
            }
        }

        fn send_frames(&mut self, _ctx: &egui::Context) {
            let Some(session) = &mut self.session else { return };
            let mut failed = false;
            while let Some(frame) = session.poll_outgoing() {
                if let Err(error) = self.link.send_frame(&frame) {
                    log::warn!("photocraft collab: frame not sent: {error}");
                    session.on_close();
                    failed = true;
                    break;
                }
            }
            if failed {
                self.reconnect_pending = true;
            }
        }

        fn step(&mut self) {
            let (events, refusal, needs_reload) = {
                let Some(session) = &mut self.session else { return };
                let mut events = Vec::new();
                let mut refusal = None;
                loop {
                    match session.step() {
                        Ok(Some(event)) => events.push(event),
                        Ok(None) => break,
                        Err(error) => {
                            refusal = Some(error);
                            break;
                        }
                    }
                }
                (events, refusal, session.needs_reload())
            };
            let mut presence_seen = false;
            for event in events {
                match event {
                    BrowserEvent::Joined { replayed, .. } => {
                        self.joined = true;
                        self.state = LinkState::Live;
                        if replayed > 0 {
                            self.dirty = true;
                        }
                        // A rejoin starts the room's board from the relay's handoff: publish the
                        // current position again instead of trusting what this page sent before.
                        self.last_presence = None;
                        presence_seen = true;
                    }
                    BrowserEvent::Accepted { .. } => {}
                    BrowserEvent::Synced { .. } => {
                        self.inflight = None;
                        self.dirty = true;
                        self.next_poll = Instant::now() + POLL;
                    }
                    BrowserEvent::Presence { .. } => presence_seen = true,
                    BrowserEvent::Committed { version, bytes } => {
                        if let Some(PendingCommit::Server(request)) = self.pending_commit.take() {
                            self.bridge.committed(request.id.as_deref(), version, bytes);
                        }
                    }
                }
            }
            if presence_seen && let Some(session) = &self.session {
                let entries = session.presence();
                self.panel.merge(entries);
            }
            if needs_reload {
                self.state = LinkState::ReloadRequired;
                self.joined = false;
                self.inflight = None;
            }
            if let Some(refusal) = refusal {
                if matches!(self.pending_commit, Some(PendingCommit::Server(_))) {
                    // The owner's replica asked the relay to commit and the relay answered. A
                    // relay without a sink (`Unsupported`) is the fallback path: encode the same
                    // document here and hand the bytes to the shared save message. Any other
                    // refusal belongs to the cabinet's request, not to an edit.
                    if refusal.code == RefusalCode::Unsupported {
                        self.commit_here();
                    } else if let Some(PendingCommit::Server(request)) = self.pending_commit.take() {
                        self.bridge.commit_failed(request.id.as_deref(), refusal.to_string());
                        if refusal.code == RefusalCode::Offline {
                            self.reconnect_pending = true;
                        } else {
                            self.refused(refusal);
                        }
                    }
                } else if refusal.code == RefusalCode::Offline {
                    self.reconnect_pending = true;
                } else {
                    self.refused(refusal);
                }
            }
        }

        fn submit(&mut self, engine: &mut Session) {
            // An edit waits in `queue` until this sends it; returning on a non-empty queue (the
            // old condition) starved the socket: the canvas changed but nothing ever crossed it.
            if !self.joined || self.inflight.is_some() {
                return;
            }
            let Some(session) = &mut self.session else { return };
            if !session.is_idle() {
                return;
            }
            // Presence moves first: it is allowed to a viewer and costs no sequence number. The
            // lane sends the first position at once (a layer change included) and a moving
            // cursor/selection/viewport at most every PRESENCE_INTERVAL.
            let layer = engine.active().filter(|st| Some(st.doc.id) == self.bound).and_then(|st| st.active_layer());
            let at = Presence { layer, cursor: self.local_cursor, selection: self.local_selection, viewport: self.local_viewport };
            if self.last_presence != Some(at) {
                let layer_moved = self.last_presence.is_none_or(|previous| previous.layer != at.layer);
                if (layer_moved || Instant::now() >= self.next_presence) && session.publish_presence(Some(at)).is_ok() {
                    self.last_presence = Some(at);
                    self.next_presence = Instant::now() + PRESENCE_INTERVAL;
                    return;
                }
            }
            if let Some((label, changes)) = self.queue.pop() {
                match session.submit(&label, changes.clone()) {
                    Ok(_) => self.inflight = Some((label, changes)),
                    Err(refusal) => {
                        log::warn!("photocraft collab: the edit {label:?} was not sent: {refusal}");
                        self.state = LinkState::Unavailable(refusal.detail);
                    }
                }
            }
        }

        fn poll_remote(&mut self) {
            if !self.joined || !self.queue.is_empty() || self.inflight.is_some() {
                return;
            }
            let Some(session) = &mut self.session else { return };
            if session.is_idle() && Instant::now() >= self.next_poll {
                if let Err(refusal) = session.sync() {
                    log::warn!("photocraft collab: the poll was refused: {refusal}");
                }
                self.next_poll = Instant::now() + POLL;
            }
        }

        /// Show the replica's document once every local edit it contains has been answered.
        ///
        /// While a Type session is open the engine's document is the editor's document: replacing
        /// it with the replica's would end the edit and drop the text the person is still typing
        /// (the committed text is already in the replica, and a commit reads the replica, so the
        /// authoritative copy is correct; only the canvas waits). Once the editor closes, the next
        /// frame shows the replica and the two converge.
        fn show(&mut self, engine: &mut Session, editor_active: bool) {
            if !self.dirty || !self.queue.is_empty() || self.inflight.is_some() || editor_active {
                return;
            }
            let Some(session) = &self.session else { return };
            if !session.is_idle() {
                return;
            }
            let Some(st) = engine.active() else { return };
            if Some(st.doc.id) != self.bound {
                return;
            }
            self.dirty = false;
            let doc = session.doc.clone();
            let queue = Arc::clone(&self.queue);
            queue.suppress_while(|| {
                if let Err(error) = engine.edit("collab.remote", |current, _| {
                    *current = doc.clone();
                    Ok(())
                }) {
                    log::warn!("photocraft collab: could not show the delivered document: {error}");
                }
            });
            if let Some(st) = engine.active_mut() {
                let top = st.doc().top_layer();
                if st.active_layer().is_none_or(|id| st.doc().layer(id).is_none()) {
                    st.set_active_layer(top);
                }
            }
        }

        /// Take the cabinet's commit commands and answer them once the lane can.
        ///
        /// The relay commits its own authoritative document first (`BrowserSession::request_commit`):
        /// the document the cabinet gets is then the server's, not whichever replica happened to
        /// answer, so an owner that missed a delivery cannot commit stale pixels. Only a relay
        /// with no sink answers `Unsupported`; then the owner's replica encodes the document the
        /// join adopted, through the same host codec the wire uses for structural steps, and the
        /// bytes go to the shared save message (a transferred `ArrayBuffer`). A commit waits
        /// until the local queue is drained and the replica is idle: the cabinet asked to save
        /// this author's document, and a queued stroke must be in it. A refusal is answered as
        /// `photocraft:failed`; the lane and the open file are untouched.
        fn handle_commits(&mut self) {
            while let Some(request) = self.commands.pop() {
                if self.pending_commit.is_some() {
                    self.bridge.commit_failed(request.id.as_deref(), "another commit is already waiting for the replica");
                    continue;
                }
                self.pending_commit = Some(PendingCommit::Waiting(request));
            }
            if !matches!(self.pending_commit, Some(PendingCommit::Waiting(_))) || !self.joined || !self.queue.is_empty() || self.inflight.is_some() {
                return;
            }
            let Some(session) = &mut self.session else { return };
            if !session.is_idle() {
                return;
            }
            match session.request_commit() {
                Ok(_) => {
                    if let Some(PendingCommit::Waiting(request)) = self.pending_commit.take() {
                        self.pending_commit = Some(PendingCommit::Server(request));
                    }
                }
                Err(refusal) => {
                    log::warn!("photocraft collab: the server commit was not sent: {refusal}");
                    if let Some(PendingCommit::Waiting(request)) = self.pending_commit.take() {
                        self.bridge.commit_failed(request.id.as_deref(), refusal.to_string());
                    }
                }
            }
        }

        /// The relay has no commit sink: encode the replica's document and hand the bytes to the
        /// shared save message. The cabinet correlates them with its commit request by `id`.
        fn commit_here(&mut self) {
            let Some(PendingCommit::Server(request)) = self.pending_commit.take() else { return };
            let Some(session) = &mut self.session else {
                self.bridge.commit_failed(request.id.as_deref(), "the replica is not joined");
                return;
            };
            // The granted role decides, not the page: a viewer or an editor cannot spend the
            // owner's commit, and the host is told before a request leaves.
            if !session.role().may_commit() {
                self.bridge.commit_failed(request.id.as_deref(), "only the owner commits the document for the cabinet");
                return;
            }
            match session.commit() {
                Ok(committed) => {
                    let size = committed.bytes.len() as u64;
                    let sent = match &self.save {
                        Some(save) => save.save(COMMIT_FILE_NAME, &committed.bytes, request.id.as_deref()),
                        None => Err("this page has no host save message for the commit bytes".to_owned()),
                    };
                    match sent {
                        Ok(()) => {
                            self.bridge.committed(request.id.as_deref(), committed.version, size);
                        }
                        Err(error) => {
                            log::warn!("photocraft collab: the commit bytes were not handed to the host: {error}");
                            self.bridge.commit_failed(request.id.as_deref(), error);
                        }
                    }
                }
                Err(refusal) => {
                    log::warn!("photocraft collab: the commit was refused: {refusal}");
                    self.bridge.commit_failed(request.id.as_deref(), refusal.to_string());
                }
            }
        }

        /// Tell the cabinet's iframe how the lane is doing: `session-state` when the status or the
        /// reason changes (a publication refusal that ends the lane included), and `presence`
        /// when the room's people change. Both are deduplicated by the bridge, so reporting on
        /// every frame loop pass is cheap; without `?host=parent` the bridge has no sink.
        fn report_host(&mut self) {
            let participants = self.peers();
            let state = match &self.state {
                LinkState::WaitingForDocument | LinkState::Connecting | LinkState::Joining | LinkState::Reconnecting => {
                    SessionState::connecting(participants.clone())
                }
                LinkState::Live => SessionState::online(participants.clone()),
                LinkState::ReloadRequired => SessionState::error(i18n::t("Reopen the file to rejoin"), participants.clone()),
                LinkState::Unavailable(reason) => SessionState::error(reason.clone(), participants.clone()),
            };
            self.bridge.state(state);
            self.bridge.presence(&participants);
        }

        /// The room as the cabinet lists it: the panel's rows with their relay roles, and this
        /// page's own peer when the relay's handoff has not named it yet.
        fn peers(&self) -> Vec<Peer> {
            let mut peers: Vec<Peer> =
                self.panel.rows().into_iter().map(|row| Peer { peer: row.peer, role: role_name(row.role).to_owned(), is_self: row.is_self }).collect();
            if !peers.iter().any(|peer| peer.is_self) {
                peers.push(Peer { peer: self.query.peer.clone(), role: role_name(self.role()).to_owned(), is_self: true });
            }
            peers
        }

        fn refused(&mut self, refusal: Refusal) {
            match refusal.code {
                RefusalCode::Stale => {
                    if let Some(edit) = self.inflight.take() {
                        self.queue.unpop(edit);
                    }
                    if let Some(session) = &mut self.session {
                        let _ = session.sync();
                    }
                }
                RefusalCode::Resync => {
                    self.state = LinkState::ReloadRequired;
                    self.joined = false;
                    self.inflight = None;
                }
                RefusalCode::Offline => {
                    self.state = LinkState::Reconnecting;
                    self.inflight = None;
                }
                RefusalCode::ReadOnly => self.state = LinkState::Unavailable(i18n::t("A viewer cannot edit").to_owned()),
                other => self.state = LinkState::Unavailable(format!("{other:?}: {}", refusal.detail)),
            }
        }
    }

    impl Drop for Lane {
        fn drop(&mut self) {
            self.queue.unbind();
            self.link.close();
        }
    }
}

#[cfg(all(target_arch = "wasm32", feature = "collab"))]
pub use lane::Lane;

#[cfg(test)]
mod tests {
    use super::{HistoryCommand, PresenceRect, SessionQuery, decode, history_command, peer_of, screen_rect, stable_actor};

    #[test]
    fn an_embedded_page_needs_the_parent_host_a_room_and_an_author() {
        assert!(SessionQuery::parse("?host=parent&room=demo&author=a@b.c").is_some());
        assert!(SessionQuery::parse("?room=demo&author=a@b.c").is_none());
        assert!(SessionQuery::parse("?host=parent&author=a@b.c").is_none());
        assert!(SessionQuery::parse("?host=parent&room=demo").is_none());
        assert!(SessionQuery::parse("?host=parent&room=../x&author=a").is_none());
        assert!(SessionQuery::parse("?host=parent&room=&author=a").is_none());
    }

    #[test]
    fn the_query_values_are_percent_decoded() {
        let query = SessionQuery::parse("?host=parent&room=de%2Dmo&author=a%40b.c").expect("a session");
        assert_eq!(query.room, "de-mo");
        assert_eq!(query.author, "a@b.c");
        assert_eq!(decode("a+b"), "a b");
        assert_eq!(decode("bad%zz"), "bad%zz");
    }

    #[test]
    fn the_peer_is_a_relay_safe_name_with_a_stable_suffix() {
        let one = peer_of("a.b@example.test");
        let two = peer_of("a-b@example.test");
        assert!(one.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'));
        assert!(one.len() <= 64);
        assert_ne!(one, two, "different authors keep different peers");
        assert_eq!(one, peer_of("a.b@example.test"));
        assert_eq!(stable_actor("a@b"), stable_actor("a@b"));
        assert_ne!(stable_actor("a@b"), 0);
    }

    #[test]
    fn the_relay_url_is_the_cabinet_endpoint_or_an_explicit_base() {
        let query = SessionQuery::parse("?host=parent&room=demo&author=a@b.c").expect("a session");
        let url = query.relay_url("https:", "office.test").expect("a url");
        assert!(url.starts_with("wss://office.test/collab/demo/session?peer="), "{url}");
        let local = query.relay_url("http:", "127.0.0.1:8000").expect("a url");
        assert!(local.starts_with("ws://127.0.0.1:8000/collab/demo/session?peer="), "{local}");
        assert_eq!(query.relay_url("https:", ""), None);

        let explicit = SessionQuery::parse("?host=parent&room=demo&author=a&relay=ws://localhost:9000/session").expect("a session");
        let url = explicit.relay_url("https:", "office.test").expect("a url");
        assert_eq!(url, format!("ws://localhost:9000/session?peer={}", explicit.peer));

        let templated = SessionQuery::parse("?host=parent&room=demo&author=a&relay=wss://relay.test/{room}?peer={peer}").expect("a session");
        assert_eq!(templated.relay_url("https:", "office.test").expect("a url"), format!("wss://relay.test/demo?peer={}", templated.peer));

        let refused = SessionQuery::parse("?host=parent&room=demo&author=a&relay=javascript:alert(1)").expect("a session");
        let url = refused.relay_url("https:", "office.test").expect("the unsafe override is ignored");
        assert!(url.starts_with("wss://office.test/collab/demo/session?peer="), "{url}");
    }

    /// The overlay places another peer's selection and viewport with the same canvas transform
    /// the document is drawn through, so a box means the same pixels on both pages.
    #[test]
    fn a_presence_rectangle_maps_through_the_canvas_view() {
        let view = craft::behavior::CanvasView::new(
            egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(600.0, 400.0)),
            craft::behavior::kurbo::Point::new(300.0, 200.0),
            1.0,
        );
        let screen = screen_rect(&view, PresenceRect::new(100.0, 50.0, 200.0, 100.0));
        assert!((screen.min - egui::pos2(100.0, 50.0)).length() < 1e-3, "{screen:?}");
        assert!((screen.max - egui::pos2(300.0, 150.0)).length() < 1e-3, "{screen:?}");

        let inverted = PresenceRect::from_bounds(30.0, 30.0, 10.0, 20.0);
        assert!(inverted.is_empty(), "an inverted pair has no area");
        assert!(!PresenceRect::new(0.0, 0.0, 1.0, 1.0).is_empty());
    }

    #[test]
    fn a_viewer_role_is_read_and_other_roles_edit() {
        let viewer = SessionQuery::parse("?host=parent&room=demo&author=a&role=viewer").expect("a session");
        assert!(viewer.viewer);
        let editor = SessionQuery::parse("?host=parent&room=demo&author=a&role=editor").expect("a session");
        assert!(!editor.viewer);
        let default = SessionQuery::parse("?host=parent&room=demo&author=a").expect("a session");
        assert!(!default.viewer);
    }

    #[test]
    fn host_bridge_reads_session_wsurl_and_token_without_leaking_the_token() {
        let query = SessionQuery::parse("?host=parent&session=s-42&wsUrl=wss%3A%2F%2Frelay.test%2Fs&token=sekret&author=a%40b.c").expect("a session");
        assert_eq!(query.room, "s-42", "a session names the room when the query has none");
        assert_eq!(query.session.as_deref(), Some("s-42"));
        assert_eq!(query.token.as_deref(), Some("sekret"));
        let url = query.relay_url("https:", "office.test").expect("a url");
        assert_eq!(url, format!("wss://relay.test/s?peer={}&session=s-42", query.peer));
        assert!(!url.contains("sekret"), "the token never enters the socket URL");

        // The cabinet's own endpoint gets the session too; `sessionId` and `ws_url` are accepted.
        let cabinet = SessionQuery::parse("?host=parent&sessionId=cab-7&author=a").expect("a session");
        let url = cabinet.relay_url("https:", "office.test").expect("a url");
        assert!(url.starts_with("wss://office.test/collab/cab-7/session?peer="), "{url}");
        assert!(url.ends_with("&session=cab-7"), "{url}");

        let secret = SessionQuery::parse("?host=parent&room=demo&author=a&token=very-secret").expect("a session");
        assert!(!format!("{secret:?}").contains("very-secret"), "debug output redacts the token");
        let owner = SessionQuery::parse("?host=parent&room=demo&author=a&role=owner").expect("a session");
        assert!(owner.owner && !owner.viewer, "role=owner is the commit-capable role");
        let editor = SessionQuery::parse("?host=parent&room=demo&author=a&role=editor").expect("a session");
        assert!(!editor.owner && !editor.viewer);
    }

    #[test]
    fn the_undo_keys_are_command_z_and_command_y_or_shift_command_z() {
        let command = egui::Modifiers { command: true, ..Default::default() };
        assert_eq!(history_command(egui::Key::Z, command), Some(HistoryCommand::Undo));
        assert_eq!(history_command(egui::Key::Y, command), Some(HistoryCommand::Redo));
        let shift = egui::Modifiers { command: true, shift: true, ..Default::default() };
        assert_eq!(history_command(egui::Key::Z, shift), Some(HistoryCommand::Redo));
        assert_eq!(history_command(egui::Key::Z, egui::Modifiers::default()), None, "a bare Z types");
        assert_eq!(history_command(egui::Key::A, command), None);
    }

    /// The keyboard contract over two real replicas: an undo pressed by one author steps that
    /// author's journal only, and redo puts the step back, leaving the other author's field alone.
    #[test]
    fn undo_from_one_author_leaves_the_other_authors_change_in_place() {
        use photocraft_collab_adapter::{Actor, DocSession, MockRelay, Role, diff};
        use photocraft_doc::{ColorMode, Document, Layer, SampleType, Size};

        fn base() -> Document {
            let mut doc = Document::new("history", Size::new(600, 600), ColorMode::Rgb, SampleType::U8);
            doc.layers.push(Layer::raster("Paint", doc.pixel_format()));
            doc
        }
        fn attach(relay: &MockRelay, peer: &str, actor: u64, role: Role) -> DocSession {
            DocSession::attach(peer, Actor(actor), role, 200, Box::new(relay.connect(peer))).expect("the relay accepts the join")
        }

        let relay = MockRelay::new(base());
        let mut alice = attach(&relay, "alice", 1, Role::Owner);
        let mut bob = attach(&relay, "bob", 2, Role::Editor);
        let layer = alice.doc.layers[0].id;

        let mut renamed = alice.doc.clone();
        renamed.layers[0].name = "Alice".into();
        alice.submit("layer.rename", diff(&alice.doc, &renamed).expect("readable")).expect("alice renames");
        bob.sync().expect("bob sees the rename");

        let mut faded = bob.doc.clone();
        faded.layers[0].opacity = 0.5;
        bob.submit("layer.opacity", diff(&bob.doc, &faded).expect("readable")).expect("bob fades");
        alice.sync().expect("alice sees the fade");

        let command = egui::Modifiers { command: true, ..Default::default() };
        assert_eq!(history_command(egui::Key::Z, command), Some(HistoryCommand::Undo));
        bob.undo().expect("bob undoes his own step");
        alice.sync().expect("alice sees the inverse");
        assert_eq!(alice.doc.layer(layer).expect("a layer").name, "Alice", "bob's undo leaves alice's rename");
        assert_eq!(alice.doc.layer(layer).expect("a layer").opacity, 1.0, "bob's fade is gone");

        assert_eq!(history_command(egui::Key::Y, command), Some(HistoryCommand::Redo));
        bob.redo().expect("bob redoes his step");
        alice.sync().expect("alice sees the redo");
        assert_eq!(alice.doc.layer(layer).expect("a layer").opacity, 0.5);

        alice.undo().expect("alice undoes her own step");
        bob.sync().expect("bob sees alice's undo");
        assert_eq!(bob.doc.layer(layer).expect("a layer").name, "Paint", "alice's rename is gone");
        assert_eq!(bob.doc.layer(layer).expect("a layer").opacity, 0.5, "bob's fade stays");
    }
}
