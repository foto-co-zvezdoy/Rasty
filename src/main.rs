mod config;
mod modules;
mod pytranslate;
include!("builtin.rs");

use anyhow::{Context, Result};
use config::Config;
use grammers_client::update::Update;
use grammers_client::message::InputMessage;
use grammers_client::tl;
use grammers_client::{Client, SignInError};
use grammers_mtsender::{InvocationError, SenderPool, UpdatesConfiguration};
use grammers_session::storages::SqliteSession;
use grammers_session::types::{PeerId, PeerKind, PeerRef};
use modules::{Action, CommandContext, Host, ModuleSet, TgCall};
use std::collections::HashMap;
use std::future::Future;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};

const VERSION: &str = env!("CARGO_PKG_VERSION");





#[derive(Clone)]
struct State {
    cfg: Arc<Config>,
    client: Client,
    modules: ModuleHandle,


    module_index: Arc<std::sync::Mutex<Vec<(String, Vec<String>)>>>,
    db_path: PathBuf,
    started: Instant,
    started_unix: i64,
    args: Arc<Vec<String>>,




    peers: Arc<std::sync::Mutex<HashMap<PeerId, PeerRef>>>,
    farms: Arc<std::sync::Mutex<HashMap<i64, FarmTask>>>,
    cmd_times: Arc<std::sync::Mutex<Vec<Instant>>>,
    api_suspend_until: Arc<std::sync::Mutex<Option<Instant>>>,
    self_bare_id: Option<i64>,
    work_dir: PathBuf,
    has_watchers: Arc<std::sync::atomic::AtomicBool>,
    infra: Arc<std::sync::Mutex<Infra>>,
    infra_path: PathBuf,


    last_ping_ms: Arc<std::sync::Mutex<Option<f64>>>,
}

impl State {
    fn set_module_index(&self, index: Vec<(String, Vec<String>)>) {
        *self.module_index.lock().unwrap() = index;
    }
    fn module_names(&self) -> Vec<String> {
        self.module_index.lock().unwrap().iter().map(|(n, _)| n.clone()).collect()
    }
}

struct FarmTask {
    handle: tokio::task::JoinHandle<()>,
    word: String,
    base: u64,
    rnd: Option<(char, u64)>,
    next_send: Arc<std::sync::atomic::AtomicI64>,
}





#[derive(Clone)]
struct ModuleHandle {
    tx: std::sync::mpsc::Sender<ModuleRequest>,
}

enum ModuleRequest {
    Load {
        path: PathBuf,
        reply: tokio::sync::oneshot::Sender<
            std::result::Result<
                (Vec<String>, Vec<(String, Vec<String>)>, Vec<Action>, bool),
                String,
            >,
        >,
    },
    Unload {
        name: String,
        reply: tokio::sync::oneshot::Sender<(bool, Vec<(String, Vec<String>)>, bool)>,
    },
    Run {
        cmd: String,
        ctx: CommandContext,
        reply: tokio::sync::oneshot::Sender<
            Option<(String, std::result::Result<Vec<Action>, String>)>,
        >,
    },
    Watcher {
        ctx: CommandContext,
        reply: tokio::sync::oneshot::Sender<Vec<Action>>,
    },
    ReadyAll {
        reply: tokio::sync::oneshot::Sender<Vec<Action>>,
    },
    Placeholder {
        name: String,
        data: serde_json::Value,
        reply: tokio::sync::oneshot::Sender<Option<String>>,
    },
}

fn module_index_of(set: &ModuleSet) -> Vec<(String, Vec<String>)> {
    set.modules
        .iter()
        .map(|m| (m.name.clone(), m.commands.keys().cloned().collect()))
        .collect()
}

fn spawn_module_thread(
    modules_dir: PathBuf,
    host: Host,
    actions_tx: tokio::sync::mpsc::UnboundedSender<Vec<Action>>,
) -> (ModuleHandle, Vec<(String, Vec<String>)>, Vec<String>, bool) {
    let (tx, rx) = std::sync::mpsc::channel::<ModuleRequest>();
    let (init_tx, init_rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("lua-modules".into())
        .spawn(move || {



            let mut set = ModuleSet::default();
            set.host = host;
            let errors = set.load_dir(&modules_dir);
            let _ = init_tx.send((module_index_of(&set), errors, set.has_watchers()));
            loop {
                let wait = set
                    .next_timer_in()
                    .unwrap_or(Duration::from_millis(500))
                    .min(Duration::from_millis(500));
                match rx.recv_timeout(wait) {
                    Ok(req) => match req {
                        ModuleRequest::Load { path, reply } => {
                            let result = set
                                .load_file(&path)
                                .map(|(cmds, actions)| {
                                    (cmds, module_index_of(&set), actions, set.has_watchers())
                                })
                                .map_err(|e| format!("{e:#}"));
                            let _ = reply.send(result);
                        }
                        ModuleRequest::Unload { name, reply } => {
                            let removed = set.unload(&name);
                            let _ = reply.send((
                                removed,
                                module_index_of(&set),
                                set.has_watchers(),
                            ));
                        }
                        ModuleRequest::Run { cmd, ctx, reply } => {
                            let _ = reply.send(set.run_command(&cmd, &ctx));
                        }
                        ModuleRequest::Watcher { ctx, reply } => {
                            let _ = reply.send(set.run_watchers(&ctx));
                        }
                        ModuleRequest::ReadyAll { reply } => {
                            let _ = reply.send(set.run_all_ready());
                        }
                        ModuleRequest::Placeholder { name, data, reply } => {
                            let _ = reply.send(set.placeholder(&name, &data));
                        }
                    },
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        let actions = set.run_due_timers();
                        if !actions.is_empty() {
                            let _ = actions_tx.send(actions);
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        })
        .expect("spawn lua-modules thread");
    let (index, errors, has_watchers) = init_rx.recv().unwrap_or_default();
    (ModuleHandle { tx }, index, errors, has_watchers)
}

impl ModuleHandle {
    async fn load(
        &self,
        path: PathBuf,
    ) -> std::result::Result<(Vec<String>, Vec<(String, Vec<String>)>, Vec<Action>, bool), String>
    {
        let (reply, rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(ModuleRequest::Load { path, reply })
            .map_err(|_| "module thread is gone".to_string())?;
        rx.await.map_err(|_| "module thread dropped reply".to_string())?
    }
    async fn unload(&self, name: String) -> (bool, Vec<(String, Vec<String>)>, bool) {
        let (reply, rx) = tokio::sync::oneshot::channel();
        if self.tx.send(ModuleRequest::Unload { name, reply }).is_err() {
            return (false, Vec::new(), false);
        }
        rx.await.unwrap_or((false, Vec::new(), false))
    }
    async fn run(
        &self,
        cmd: String,
        ctx: CommandContext,
    ) -> Option<(String, std::result::Result<Vec<Action>, String>)> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        if self.tx.send(ModuleRequest::Run { cmd, ctx, reply }).is_err() {
            return None;
        }
        rx.await.ok().flatten()
    }
    async fn watcher(&self, ctx: CommandContext) -> Vec<Action> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        if self.tx.send(ModuleRequest::Watcher { ctx, reply }).is_err() {
            return Vec::new();
        }
        rx.await.unwrap_or_default()
    }
    async fn ready_all(&self) -> Vec<Action> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        if self.tx.send(ModuleRequest::ReadyAll { reply }).is_err() {
            return Vec::new();
        }
        rx.await.unwrap_or_default()
    }
    async fn placeholder(&self, name: &str, data: serde_json::Value) -> Option<String> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        if self
            .tx
            .send(ModuleRequest::Placeholder {
                name: name.to_string(),
                data,
                reply,
            })
            .is_err()
        {
            return None;
        }
        match tokio::time::timeout(Duration::from_secs(2), rx).await {
            Ok(Ok(v)) => v,
            _ => None,
        }
    }
}

fn print_help() {
    println!(
        "elys-rust {VERSION} — modular Telegram userbot (Rust, grammers)\n\
         \n\
         USAGE:\n    elys-rust [--config <path>]\n    elys-rust --help | --version\n\
         \n\
         Config defaults to ./config.toml (see config.example.toml).\n\
         Commands are typed in Telegram with the configured prefix (default '.'):\n\
         \x20 .ping .info .help .modules .unload <name> .dlm <url> .restart"
    );
}

fn rss_mb() -> f64 {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                if let Some(kb) = rest
                    .trim()
                    .strip_suffix("kB")
                    .and_then(|v| v.trim().parse::<f64>().ok())
                {
                    return kb / 1024.0;
                }
            }
        }
    }
    0.0
}



async fn with_flood<T, F, Fut>(mut op: F) -> std::result::Result<T, InvocationError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = std::result::Result<T, InvocationError>>,
{
    let mut attempt = 0;
    loop {
        match op().await {
            Ok(v) => return Ok(v),
            Err(InvocationError::Rpc(rpc))
                if (rpc.name == "FLOOD_WAIT"
                    || rpc.name == "FLOOD_PREMIUM_WAIT"
                    || rpc.name == "SLOWMODE_WAIT")
                    && attempt < 5 =>
            {
                let wait = rpc.value.unwrap_or(5) as u64 + 1;
                warn!("{}: waiting {wait}s (attempt {})", rpc.name, attempt + 1);
                tokio::time::sleep(Duration::from_secs(wait)).await;
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}


fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}



fn cem(id: i64, fallback: &str) -> String {
    format!("<tg-emoji emoji-id=\"{id}\">{fallback}</tg-emoji>")
}

fn fmt_uptime_hms(d: Duration) -> String {
    let s = d.as_secs();
    format!("{}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
}

fn os_name() -> String {
    if let Ok(release) = std::fs::read_to_string("/etc/os-release") {
        for line in release.lines() {
            if let Some(v) = line.strip_prefix("PRETTY_NAME=") {
                return v.trim().trim_matches('"').to_string();
            }
        }
    }
    "Linux".to_string()
}

fn load_pct() -> f64 {
    let load1 = std::fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|s| s.split_whitespace().next().and_then(|v| v.parse::<f64>().ok()))
        .unwrap_or(0.0);
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as f64;
    load1 / cores * 100.0
}




fn parse_markup(html: &str) -> (String, Vec<tl::enums::MessageEntity>) {
    #[derive(Clone)]
    enum Kind { Bold, Code, Blockquote, CustomEmoji(i64) }
    let mut text = String::new();
    let mut entities: Vec<tl::enums::MessageEntity> = Vec::new();
    let mut stack: Vec<(Kind, i32)> = Vec::new();
    let utf16_len = |t: &str| t.encode_utf16().count() as i32;
    let mut rest = html;
    while !rest.is_empty() {
        if let Some(stripped) = rest.strip_prefix('<') {
            if let Some(end) = stripped.find('>') {
                let tag = &stripped[..end];
                let cur = utf16_len(&text);
                match tag {
                    "b" => stack.push((Kind::Bold, cur)),
                    "code" => stack.push((Kind::Code, cur)),
                    "blockquote" => stack.push((Kind::Blockquote, cur)),
                    "/b" | "/code" | "/blockquote" | "/tg-emoji" => {
                        if let Some((kind, start)) = stack.pop() {
                            let length = cur - start;
                            if length > 0 {
                                entities.push(match kind {
                                    Kind::Bold => tl::types::MessageEntityBold { offset: start, length }.into(),
                                    Kind::Code => tl::types::MessageEntityCode { offset: start, length }.into(),
                                    Kind::Blockquote => tl::types::MessageEntityBlockquote { collapsed: false, offset: start, length }.into(),
                                    Kind::CustomEmoji(document_id) => tl::types::MessageEntityCustomEmoji { offset: start, length, document_id }.into(),
                                });
                            }
                        }
                    }
                    _ if tag.starts_with("tg-emoji") => {
                        let id = tag
                            .split("emoji-id=\"")
                            .nth(1)
                            .and_then(|v| v.split('"').next())
                            .and_then(|v| v.parse::<i64>().ok())
                            .unwrap_or(0);
                        stack.push((Kind::CustomEmoji(id), cur));
                    }
                    _ => {}
                }
                rest = &stripped[end + 1..];
                continue;
            }
        }
        let ch = rest.chars().next().unwrap();
        if ch == '&' {
            if let Some(r) = rest.strip_prefix("&amp;") { text.push('&'); rest = r; continue; }
            if let Some(r) = rest.strip_prefix("&lt;") { text.push('<'); rest = r; continue; }
            if let Some(r) = rest.strip_prefix("&gt;") { text.push('>'); rest = r; continue; }
        }
        text.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    (text, entities)
}




async fn resolve_peer_ref(
    state: &State,
    peer_id: PeerId,
    msg: Option<&grammers_client::update::Message>,
) -> PeerRef {


    if let Some(r) = state.peers.lock().unwrap().get(&peer_id) {
        return *r;
    }
    if let Some(m) = msg {
        if let Ok(Some(r)) = m.peer_ref().await {
            state.peers.lock().unwrap().insert(peer_id, r);
            return r;
        }
    }
    let mut iter = state.client.iter_dialogs();
    loop {
        match iter.next().await {
            Ok(Some(dialog)) => {
                let r = dialog.peer_ref();
                state.peers.lock().unwrap().insert(dialog.peer_id(), r);
                if dialog.peer_id() == peer_id {
                    return r;
                }
            }
            Ok(None) => break,
            Err(e) => {
                warn!("resolve_peer_ref: iter_dialogs failed: {e}");
                break;
            }
        }
    }
    peer_id.to_ambient_ref()
}



async fn warm_peers(state: &State) {
    let mut iter = state.client.iter_dialogs();
    let mut n = 0usize;
    loop {
        match tokio::time::timeout(Duration::from_secs(15), iter.next()).await {
            Ok(Ok(Some(dialog))) => {
                state.peers.lock().unwrap().insert(dialog.peer_id(), dialog.peer_ref());
                n += 1;
                if n >= 5000 { warn!("warm_peers: cap 5000 reached"); break; }
            }
            Ok(Ok(None)) => break,
            Ok(Err(e)) => {
                warn!("warm_peers: iter_dialogs failed after {n}: {e}");
                break;
            }
            Err(_) => {
                warn!("warm_peers: iter_dialogs timed out after {n}");
                break;
            }
        }
    }
    info!("peer cache warmed: {n} dialogs");
}




async fn edit_html(state: &State, msg: &grammers_client::update::Message, html: String) {
    let peer = resolve_peer_ref(state, msg.peer_id(), Some(msg)).await;
    let client = state.client.clone();
    let id = msg.id();
    if let Err(e) = with_flood(|| {
        let client = client.clone();
        let html = html.clone();
        async move {
            let (text, entities) = parse_markup(&html);
            client
                .edit_message(peer, id, InputMessage::new().text(text).fmt_entities(entities))
                .await
        }
    })
    .await
    {
        error!("edit_html failed: {e}");
    }
}

async fn respond_html(state: &State, msg: &grammers_client::update::Message, html: String) {
    let peer = resolve_peer_ref(state, msg.peer_id(), Some(msg)).await;
    let client = state.client.clone();
    let id = msg.id();
    if let Err(e) = with_flood(|| {
        let client = client.clone();
        let html = html.clone();
        async move {
            let (text, entities) = parse_markup(&html);
            client
                .send_message(
                    peer,
                    InputMessage::new()
                        .text(text)
                        .fmt_entities(entities)
                        .reply_to(Some(id)),
                )
                .await
                .map(|_| ())
        }
    })
    .await
    {
        error!("respond_html failed: {e}");
    }
}

fn input_html(html: &str) -> InputMessage {
    let (text, entities) = parse_markup(html);
    InputMessage::new().text(text).fmt_entities(entities)
}


async fn execute_actions(
    state: &State,
    msg: Option<&grammers_client::update::Message>,
    actions: Vec<Action>,
) {
    for action in actions {
        match action {
            Action::Edit(t) => match msg {
                Some(m) => edit_html(state, m, t).await,
                None => warn!("module edit without a message context, skipped"),
            },
            Action::Reply(t) => match msg {
                Some(m) => respond_html(state, m, t).await,
                None => warn!("module reply without a message context, skipped"),
            },
            Action::SleepMs(ms) => {
                tokio::time::sleep(Duration::from_millis(ms.min(30_000))).await;
            }
            Action::React(emoji) => {
                if let Some(msg) = msg {
                    let peer = resolve_peer_ref(state, msg.peer_id(), Some(msg)).await;
                    if let Err(e) =
                        state.client.send_reactions(peer, msg.id(), emoji.as_str()).await
                    {
                        error!("module react failed: {e}");
                    }
                }
            }
            Action::Delete => {
                let Some(msg) = msg else { continue };
                let peer = resolve_peer_ref(state, msg.peer_id(), Some(msg)).await;
                let client = state.client.clone();
                let id = msg.id();
                if let Err(e) = with_flood(|| {
                    let client = client.clone();
                    async move { client.delete_messages(peer, &[id]).await.map(|_| ()) }
                })
                .await
                {
                    error!("module delete failed: {e}");
                }
            }
            Action::SendMessage { chat_id, text } => {
                let Some(peer_id) = PeerId::from_bot_api_dialog_id(chat_id) else {
                    error!("tg.send_message: invalid chat_id {chat_id}");
                    continue;
                };
                let peer = resolve_peer_ref(state, peer_id, None).await;
                let client = state.client.clone();
                if let Err(e) = with_flood(|| {
                    let client = client.clone();
                    let text = text.clone();
                    async move {
                        client
                            .send_message(peer, input_html(&text))
                            .await
                            .map(|_| ())
                    }
                })
                .await
                {
                    error!("tg.send_message failed: {e}");
                }
            }
            Action::SendFile {
                chat_id,
                path,
                caption,
                as_photo,
            } => {
                let Some(peer_id) = PeerId::from_bot_api_dialog_id(chat_id) else {
                    error!("tg.send_file: invalid chat_id {chat_id}");
                    continue;
                };
                let peer = resolve_peer_ref(state, peer_id, None).await;
                let client = state.client.clone();
                if let Err(e) = with_flood(|| {
                    let client = client.clone();
                    let path = path.clone();
                    let caption = caption.clone();
                    async move {
                        let uploaded = client.upload_file(&path).await?;
                        let input = if as_photo {
                            input_html(&caption).photo(uploaded)
                        } else {
                            input_html(&caption).document(uploaded)
                        };
                        client.send_message(peer, input).await.map(|_| ())
                    }
                })
                .await
                {
                    error!("tg.send_file failed: {e}");
                }
            }
        }
    }
}


async fn build_command_context(
    msg: &grammers_client::update::Message,
    args: String,
) -> CommandContext {
    let replied = if msg.reply_to_message_id().is_some() {
        msg.get_reply().await.ok().flatten()
    } else {
        None
    };
    let (reply_has_media, reply_ttl, reply_file_ext) = replied
        .as_ref()
        .map(|m| media_info(m))
        .unwrap_or((false, 0, String::new()));
    CommandContext {
        args,
        chat_id: msg.peer_id().bot_api_dialog_id().unwrap_or(0),
        sender_id: msg
            .sender_id()
            .and_then(|id| id.bot_api_dialog_id())
            .unwrap_or(0),
        msg_id: msg.id() as i64,
        text: msg.text().to_string(),
        date: msg.date().as_second(),
        outgoing: msg.outgoing(),
        chat_type: match msg.peer_id().kind() {
            PeerKind::User => "private".to_string(),
            PeerKind::Chat => "group".to_string(),
            PeerKind::Channel => "channel".to_string(),
            _ => "unknown".to_string(),
        },
        sender_name: msg
            .sender()
            .and_then(|p| p.name().map(|n| n.to_string()))
            .unwrap_or_default(),
        reply_text: replied
            .as_ref()
            .map(|m| m.text().to_string())
            .unwrap_or_default(),
        reply_sender_id: replied
            .as_ref()
            .and_then(|m| m.sender_id())
            .and_then(|id| id.bot_api_dialog_id())
            .unwrap_or(0),
        reply_msg_id: replied.as_ref().map(|m| m.id() as i64).unwrap_or(0),
        reply_has_media,
        reply_ttl,
        reply_file_ext,
    }
}


fn media_info(msg: &grammers_client::message::Message) -> (bool, i64, String) {
    let tl::enums::Message::Message(m) = &msg.raw else {
        return (false, 0, String::new());
    };
    match &m.media {
        Some(tl::enums::MessageMedia::Photo(p)) => {
            (true, p.ttl_seconds.unwrap_or(0) as i64, ".jpg".to_string())
        }
        Some(tl::enums::MessageMedia::Document(d)) => {
            let ext = match &d.document {
                Some(tl::enums::Document::Document(doc)) => doc
                    .attributes
                    .iter()
                    .find_map(|a| match a {
                        tl::enums::DocumentAttribute::Filename(f) => f
                            .file_name
                            .rsplit_once('.')
                            .map(|(_, e)| format!(".{e}")),
                        _ => None,
                    })
                    .unwrap_or_default(),
                _ => String::new(),
            };
            (true, d.ttl_seconds.unwrap_or(0) as i64, ext)
        }
        Some(_) => (true, 0, String::new()),
        None => (false, 0, String::new()),
    }
}

fn media_type_of(msg: &grammers_client::message::Message) -> &'static str {
    let tl::enums::Message::Message(m) = &msg.raw else {
        return "service";
    };
    match &m.media {
        None => "text",
        Some(tl::enums::MessageMedia::Photo(_)) => "photo",
        Some(tl::enums::MessageMedia::Document(_)) => "document",
        Some(tl::enums::MessageMedia::Geo(_)) => "geo",
        Some(tl::enums::MessageMedia::Contact(_)) => "contact",
        Some(tl::enums::MessageMedia::Poll(_)) => "poll",
        Some(tl::enums::MessageMedia::WebPage(_)) => "webpage",
        Some(_) => "media",
    }
}

fn msg_json(msg: &grammers_client::message::Message) -> serde_json::Value {
    let (has_media, ttl, ext) = media_info(msg);
    serde_json::json!({
        "id": msg.id(),
        "chat_id": msg.peer_id().bot_api_dialog_id().unwrap_or(0),
        "sender_id": msg.sender_id().and_then(|id| id.bot_api_dialog_id()).unwrap_or(0),
        "sender_name": msg.sender().and_then(|p| p.name().map(|n| n.to_string())),
        "text": msg.text(),
        "date": msg.date().as_second(),
        "outgoing": msg.outgoing(),
        "reply_to_id": msg.reply_to_message_id(),
        "has_media": has_media,
        "media_type": media_type_of(msg),
        "ttl": ttl,
        "file_ext": ext,
        "views": msg.view_count(),
        "pinned": msg.pinned(),
    })
}

fn peer_json(peer: &grammers_client::peer::Peer) -> serde_json::Value {
    use grammers_client::peer::Peer;
    let (kind, bot) = match peer {
        Peer::User(u) => ("user", u.is_bot()),
        Peer::Group(_) => ("group", false),
        Peer::Channel(_) => ("channel", false),
        _ => ("unknown", false),
    };
    serde_json::json!({
        "id": peer.id().bot_api_dialog_id().unwrap_or(0),
        "name": peer.name(),
        "username": peer.username(),
        "kind": kind,
        "bot": bot,
    })
}



async fn resolve_chat_value(
    state: &State,
    value: &serde_json::Value,
) -> std::result::Result<PeerRef, String> {
    match value {
        serde_json::Value::Number(n) => {
            let id = n.as_i64().ok_or("chat id must be an integer")?;
            let peer_id = PeerId::from_bot_api_dialog_id(id)
                .ok_or_else(|| format!("invalid chat id {id}"))?;
            Ok(resolve_peer_ref(state, peer_id, None).await)
        }
        serde_json::Value::String(s) => {
            let s = s.trim();
            if s == "me" || s == "self" {
                let id = state.self_bare_id.ok_or("own id is unknown")?;
                let peer_id = PeerId::from_bot_api_dialog_id(id)
                    .ok_or("invalid own id")?;
                return Ok(resolve_peer_ref(state, peer_id, None).await);
            }
            if let Ok(id) = s.parse::<i64>() {
                let peer_id = PeerId::from_bot_api_dialog_id(id)
                    .ok_or_else(|| format!("invalid chat id {id}"))?;
                return Ok(resolve_peer_ref(state, peer_id, None).await);
            }
            let name = s.trim_start_matches('@');
            match state.client.resolve_username(name).await {
                Ok(Some(peer)) => {
                    let peer_id = peer.id();
                    match peer.to_ref().await {
                        Ok(Some(r)) => {
                            state.peers.lock().unwrap().insert(peer_id, r);
                            Ok(r)
                        }
                        _ => Ok(resolve_peer_ref(state, peer_id, None).await),
                    }
                }
                Ok(None) => Err(format!("@{name} not found")),
                Err(e) => Err(format!("resolve @{name}: {e}")),
            }
        }
        _ => Err("chat argument must be a number id or a username string".to_string()),
    }
}



async fn resolve_user_ref(
    state: &State,
    chat: PeerRef,
    value: &serde_json::Value,
) -> std::result::Result<PeerRef, String> {
    if let serde_json::Value::String(s) = value {
        if s.trim() != "me" && s.trim().parse::<i64>().is_err() {
            return resolve_chat_value(state, value).await;
        }
    }
    let id = match value {
        serde_json::Value::Number(n) => n.as_i64().ok_or("user id must be an integer")?,
        serde_json::Value::String(s) if s.trim() == "me" => {
            state.self_bare_id.ok_or("own id is unknown")?
        }
        serde_json::Value::String(s) => s
            .trim()
            .parse::<i64>()
            .map_err(|_| "user id must be an integer or username".to_string())?,
        _ => return Err("user argument must be a number id or username".to_string()),
    };
    let peer_id = PeerId::from_bot_api_dialog_id(id)
        .ok_or_else(|| format!("invalid user id {id}"))?;
    if let Some(r) = state.peers.lock().unwrap().get(&peer_id) {
        return Ok(*r);
    }
    if let Ok(peer) = state.client.resolve_peer(peer_id.to_ambient_ref()).await {
        if let Ok(Some(r)) = peer.to_ref().await {
            state.peers.lock().unwrap().insert(peer_id, r);
            return Ok(r);
        }
    }
    let mut iter = state.client.iter_participants(chat);
    let mut scanned = 0usize;
    loop {
        match iter.next().await {
            Ok(Some(participant)) => {
                scanned += 1;
                if participant.user.id() == peer_id {
                    if let Ok(Some(r)) = participant.user.to_ref().await {
                        state.peers.lock().unwrap().insert(peer_id, r);
                        return Ok(r);
                    }
                    return Err(format!(
                        "user {id} is in the chat but Telegram gave no access_hash"
                    ));
                }
                if scanned >= 5000 {
                    break;
                }
            }
            Ok(None) => break,
            Err(e) => return Err(format!("participants: {e}")),
        }
    }
    Err(format!(
        "user {id} not found among chat participants (scanned {scanned})"
    ))
}

fn param<'a>(params: &'a [serde_json::Value], i: usize) -> &'a serde_json::Value {
    params.get(i).unwrap_or(&serde_json::Value::Null)
}

fn param_str(params: &[serde_json::Value], i: usize) -> String {
    param(params, i).as_str().unwrap_or_default().to_string()
}

fn param_i64(params: &[serde_json::Value], i: usize, default: i64) -> i64 {
    param(params, i).as_i64().unwrap_or(default)
}

fn param_ids(params: &[serde_json::Value], i: usize) -> Vec<i32> {
    match param(params, i) {
        serde_json::Value::Array(items) => items
            .iter()
            .filter_map(|v| v.as_i64().map(|n| n as i32))
            .collect(),
        serde_json::Value::Number(n) => n.as_i64().map(|v| vec![v as i32]).unwrap_or_default(),
        _ => Vec::new(),
    }
}

macro_rules! collect_iter {
    ($iter:expr, $limit:expr) => {{
        let mut iter = $iter;
        let mut out = Vec::new();
        let mut result: std::result::Result<serde_json::Value, String> =
            Ok(serde_json::Value::Array(Vec::new()));
        while out.len() < $limit {
            match iter.next().await {
                Ok(Some(msg)) => out.push(msg_json(&msg)),
                Ok(None) => break,
                Err(e) => {
                    result = Err(e.to_string());
                    break;
                }
            }
        }
        if result.is_ok() {
            result = Ok(serde_json::Value::Array(out));
        }
        result
    }};
}



async fn tg_bridge(
    state: &State,
    call: TgCall,
) -> std::result::Result<serde_json::Value, String> {
    let params: Vec<serde_json::Value> = match &call.params {
        serde_json::Value::Array(items) => items.clone(),
        _ => Vec::new(),
    };
    let client = &state.client;
    match call.method.as_str() {
        "me" => {
            let me = client.get_me().await.map_err(|e| e.to_string())?;
            Ok(serde_json::json!({
                "id": me.id().bot_api_dialog_id().unwrap_or(0),
                "name": me.full_name(),
                "first_name": me.first_name(),
                "username": me.username(),
                "bot": me.is_bot(),
            }))
        }
        "resolve" => {
            let peer_ref = resolve_chat_value(state, param(&params, 0)).await?;
            let peer = client
                .resolve_peer(peer_ref)
                .await
                .map_err(|e| e.to_string())?;
            Ok(peer_json(&peer))
        }
        "user_info" => {
            let chat = resolve_chat_value(state, param(&params, 0)).await?;
            let mut info = match client.resolve_peer(chat).await {
                Ok(peer) => peer_json(&peer),
                Err(_) => serde_json::json!({"id": param(&params, 0)}),
            };
            if let Ok(res) = client
                .invoke(&tl::functions::users::GetFullUser { id: chat.into() })
                .await
            {
                let tl::enums::users::UserFull::Full(full) = res;
                let tl::enums::UserFull::Full(f) = &full.full_user;
                if let Some(obj) = info.as_object_mut() {
                    obj.insert("about".into(), serde_json::json!(f.about));
                    obj.insert(
                        "common_chats".into(),
                        serde_json::json!(f.common_chats_count),
                    );
                }
            }
            Ok(info)
        }
        "chat_info" => {
            let chat = resolve_chat_value(state, param(&params, 0)).await?;
            let mut info = match client.resolve_peer(chat).await {
                Ok(peer) => peer_json(&peer),
                Err(e) => return Err(e.to_string()),
            };
            let full = match chat.id.kind() {
                PeerKind::Channel => client
                    .invoke(&tl::functions::channels::GetFullChannel {
                        channel: chat.into(),
                    })
                    .await
                    .ok(),
                PeerKind::Chat => {
                    let chat_id = chat.id.bot_api_dialog_id().unwrap_or(0);
                    client
                        .invoke(&tl::functions::messages::GetFullChat {
                            chat_id: -chat_id,
                        })
                        .await
                        .ok()
                }
                _ => None,
            };
            if let (Some(full), Some(obj)) = (full, info.as_object_mut()) {
                let tl::enums::messages::ChatFull::Full(full) = full;
                match full.full_chat {
                    tl::enums::ChatFull::ChannelFull(f) => {
                        obj.insert("about".into(), serde_json::json!(f.about));
                        obj.insert(
                            "participants".into(),
                            serde_json::json!(f.participants_count),
                        );
                        obj.insert("admins".into(), serde_json::json!(f.admins_count));
                        obj.insert("online".into(), serde_json::json!(f.online_count));
                        obj.insert("pinned_id".into(), serde_json::json!(f.pinned_msg_id));
                    }
                    tl::enums::ChatFull::Full(f) => {
                        obj.insert("about".into(), serde_json::json!(f.about));
                        obj.insert("pinned_id".into(), serde_json::json!(f.pinned_msg_id));
                    }
                    _ => {}
                }
            }
            Ok(info)
        }
        "dialogs" => {
            let limit = param_i64(&params, 0, 100).clamp(1, 1000) as usize;
            let mut iter = client.iter_dialogs();
            let mut out = Vec::new();
            while out.len() < limit {
                match iter.next().await {
                    Ok(Some(dialog)) => {
                        let mut item = peer_json(&dialog.peer);
                        if let Some(obj) = item.as_object_mut() {
                            let unread = match &dialog.raw {
                                tl::enums::Dialog::Dialog(d) => d.unread_count,
                                _ => 0,
                            };
                            obj.insert("unread".into(), serde_json::json!(unread));
                            obj.insert(
                                "last_message".into(),
                                dialog
                                    .last_message
                                    .as_ref()
                                    .map(|m| serde_json::json!(m.text()))
                                    .unwrap_or(serde_json::Value::Null),
                            );
                        }
                        out.push(item);
                    }
                    Ok(None) => break,
                    Err(e) => return Err(e.to_string()),
                }
            }
            Ok(serde_json::Value::Array(out))
        }
        "history" => {
            let chat = resolve_chat_value(state, param(&params, 0)).await?;
            let limit = param_i64(&params, 1, 100).clamp(1, 500) as usize;
            let offset_id = param_i64(&params, 2, 0) as i32;
            let mut iter = client.iter_messages(chat).limit(limit);
            if offset_id != 0 {
                iter = iter.offset_id(offset_id);
            }
            collect_iter!(iter, limit)
        }
        "get_message" => {
            let chat = resolve_chat_value(state, param(&params, 0)).await?;
            let id = param_i64(&params, 1, 0) as i32;
            let msgs = client
                .get_messages_by_id(chat, &[id])
                .await
                .map_err(|e| e.to_string())?;
            Ok(msgs
                .into_iter()
                .next()
                .flatten()
                .map(|m| msg_json(&m))
                .unwrap_or(serde_json::Value::Null))
        }
        "get_messages" => {
            let chat = resolve_chat_value(state, param(&params, 0)).await?;
            let ids = param_ids(&params, 1);
            if ids.len() > 100 {
                return Err("get_messages: at most 100 ids per call".to_string());
            }
            let msgs = client
                .get_messages_by_id(chat, &ids)
                .await
                .map_err(|e| e.to_string())?;
            Ok(serde_json::Value::Array(
                msgs.into_iter()
                    .map(|m| m.map(|m| msg_json(&m)).unwrap_or(serde_json::Value::Null))
                    .collect(),
            ))
        }
        "search" => {
            let chat = resolve_chat_value(state, param(&params, 0)).await?;
            let query = param_str(&params, 1);
            let limit = param_i64(&params, 2, 100).clamp(1, 500) as usize;
            let iter = client.search_messages(chat).query(&query);
            collect_iter!(iter, limit)
        }
        "search_global" => {
            let query = param_str(&params, 0);
            let limit = param_i64(&params, 1, 100).clamp(1, 500) as usize;
            let iter = client.search_all_messages().query(&query);
            collect_iter!(iter, limit)
        }
        "participants" => {
            let chat = resolve_chat_value(state, param(&params, 0)).await?;
            let limit = param_i64(&params, 1, 200).clamp(1, 1000) as usize;
            let mut iter = client.iter_participants(chat);
            let mut out = Vec::new();
            while out.len() < limit {
                match iter.next().await {
                    Ok(Some(p)) => {
                        let role = format!("{:?}", p.role);
                        let role = if role.starts_with("Creator") {
                            "creator"
                        } else if role.starts_with("Admin") {
                            "admin"
                        } else if role.starts_with("Banned") {
                            "banned"
                        } else if role.starts_with("Left") {
                            "left"
                        } else {
                            "member"
                        };
                        out.push(serde_json::json!({
                            "id": p.user.id().bot_api_dialog_id().unwrap_or(0),
                            "name": p.user.full_name(),
                            "username": p.user.username(),
                            "bot": p.user.is_bot(),
                            "role": role,
                        }));
                    }
                    Ok(None) => break,
                    Err(e) => return Err(e.to_string()),
                }
            }
            Ok(serde_json::Value::Array(out))
        }
        "pinned" => {
            let chat = resolve_chat_value(state, param(&params, 0)).await?;
            let msg = client
                .get_pinned_message(chat)
                .await
                .map_err(|e| e.to_string())?;
            Ok(msg.map(|m| msg_json(&m)).unwrap_or(serde_json::Value::Null))
        }
        "send_message" => {
            let chat = resolve_chat_value(state, param(&params, 0)).await?;
            let text = param_str(&params, 1);
            let reply_to = param(&params, 2).as_i64().filter(|v| *v != 0).map(|v| v as i32);
            let client2 = client.clone();
            let sent = with_flood(|| {
                let client = client2.clone();
                let text = text.clone();
                async move {
                    client
                        .send_message(chat, input_html(&text).reply_to(reply_to))
                        .await
                }
            })
            .await
            .map_err(|e| e.to_string())?;
            Ok(serde_json::json!(sent.id()))
        }
        "edit_message" => {
            let chat = resolve_chat_value(state, param(&params, 0)).await?;
            let id = param_i64(&params, 1, 0) as i32;
            let text = param_str(&params, 2);
            let client2 = client.clone();
            with_flood(|| {
                let client = client2.clone();
                let text = text.clone();
                async move { client.edit_message(chat, id, input_html(&text)).await }
            })
            .await
            .map_err(|e| e.to_string())?;
            Ok(serde_json::json!(true))
        }
        "delete_messages" => {
            let chat = resolve_chat_value(state, param(&params, 0)).await?;
            let ids = param_ids(&params, 1);
            let client2 = client.clone();
            let deleted = with_flood(|| {
                let client = client2.clone();
                let ids = ids.clone();
                async move { client.delete_messages(chat, &ids).await }
            })
            .await
            .map_err(|e| e.to_string())?;
            Ok(serde_json::json!(deleted))
        }
        "forward" => {
            let from = resolve_chat_value(state, param(&params, 0)).await?;
            let to = resolve_chat_value(state, param(&params, 1)).await?;
            let ids = param_ids(&params, 2);
            let sent = client
                .forward_messages(to, &ids, from)
                .await
                .map_err(|e| e.to_string())?;
            Ok(serde_json::Value::Array(
                sent.into_iter()
                    .map(|m| {
                        m.map(|m| serde_json::json!(m.id()))
                            .unwrap_or(serde_json::Value::Null)
                    })
                    .collect(),
            ))
        }
        "react" => {
            let chat = resolve_chat_value(state, param(&params, 0)).await?;
            let id = param_i64(&params, 1, 0) as i32;
            let emoji = param_str(&params, 2);
            if emoji.is_empty() {
                client
                    .send_reactions(
                        chat,
                        id,
                        grammers_client::message::InputReactions::remove(),
                    )
                    .await
                    .map_err(|e| e.to_string())?;
            } else {
                client
                    .send_reactions(chat, id, emoji.as_str())
                    .await
                    .map_err(|e| e.to_string())?;
            }
            Ok(serde_json::json!(true))
        }
        "pin" => {
            let chat = resolve_chat_value(state, param(&params, 0)).await?;
            client
                .pin_message(chat, param_i64(&params, 1, 0) as i32)
                .await
                .map_err(|e| e.to_string())?;
            Ok(serde_json::json!(true))
        }
        "unpin" => {
            let chat = resolve_chat_value(state, param(&params, 0)).await?;
            client
                .unpin_message(chat, param_i64(&params, 1, 0) as i32)
                .await
                .map_err(|e| e.to_string())?;
            Ok(serde_json::json!(true))
        }
        "unpin_all" => {
            let chat = resolve_chat_value(state, param(&params, 0)).await?;
            client
                .unpin_all_messages(chat)
                .await
                .map_err(|e| e.to_string())?;
            Ok(serde_json::json!(true))
        }
        "mark_read" => {
            let chat = resolve_chat_value(state, param(&params, 0)).await?;
            client.mark_as_read(chat).await.map_err(|e| e.to_string())?;
            Ok(serde_json::json!(true))
        }
        "typing" => {
            let chat = resolve_chat_value(state, param(&params, 0)).await?;
            client
                .action(chat)
                .oneshot(tl::types::SendMessageTypingAction {})
                .await
                .map_err(|e| e.to_string())?;
            Ok(serde_json::json!(true))
        }
        "send_media" => {
            let chat = resolve_chat_value(state, param(&params, 0)).await?;
            let source = param(&params, 1).clone();
            let caption = param_str(&params, 2);
            let reply_to = param(&params, 3).as_i64().filter(|v| *v != 0).map(|v| v as i32);
            let as_photo = param(&params, 4).as_bool().unwrap_or(false);
            let (path, cleanup) = if let Some(url) = source.get("url").and_then(|v| v.as_str())
            {
                let url = url.to_string();
                let dir = state.work_dir.join("downloads");
                std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                let name = url
                    .split('?')
                    .next()
                    .unwrap_or(&url)
                    .rsplit('/')
                    .next()
                    .filter(|f| !f.is_empty() && f.contains('.'))
                    .unwrap_or(if as_photo { "photo.jpg" } else { "file.bin" })
                    .to_string();
                let path = dir.join(format!(".send-{}-{name}", std::process::id()));
                let path2 = path.clone();
                tokio::task::spawn_blocking(move || {
                    let resp = ureq::AgentBuilder::new()
                        .timeout(Duration::from_secs(60))
                        .build()
                        .get(&url)
                        .call()
                        .map_err(|e| format!("download {url}: {e}"))?;
                    let mut buf = Vec::new();
                    use std::io::Read;
                    resp.into_reader()
                        .take(20 * 1024 * 1024 + 1)
                        .read_to_end(&mut buf)
                        .map_err(|e| format!("download read: {e}"))?;
                    if buf.len() > 20 * 1024 * 1024 {
                        return Err("file larger than 20 MiB, refusing".to_string());
                    }
                    std::fs::write(&path2, &buf).map_err(|e| e.to_string())?;
                    Ok::<(), String>(())
                })
                .await
                .map_err(|e| e.to_string())??;
                (path, true)
            } else if let Some(p) = source.get("path").and_then(|v| v.as_str()) {
                (PathBuf::from(p), false)
            } else {
                return Err("send_media: source must be {url=...} or {path=...}".to_string());
            };
            let result = async {
                let uploaded = client.upload_file(&path).await.map_err(|e| e.to_string())?;
                let input = if as_photo {
                    input_html(&caption).photo(uploaded).reply_to(reply_to)
                } else {
                    input_html(&caption).document(uploaded).reply_to(reply_to)
                };
                let sent = client
                    .send_message(chat, input)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok::<i32, String>(sent.id())
            }
            .await;
            if cleanup {
                let _ = std::fs::remove_file(&path);
            }
            Ok(serde_json::json!(result?))
        }
        "inline" => {
            let bot = resolve_chat_value(state, param(&params, 0)).await?;
            let query = param_str(&params, 1);
            let mut iter = client.inline_query(bot, &query);
            if !param(&params, 2).is_null() {
                let peer = resolve_chat_value(state, param(&params, 2)).await?;
                iter = iter.peer(peer);
            }
            let mut out = Vec::new();
            loop {
                match iter.next().await {
                    Ok(Some(result)) => {
                        let (title, description, kind) = match &result.raw {
                            tl::enums::BotInlineResult::Result(r) => {
                                (r.title.clone(), r.description.clone(), r.r#type.clone())
                            }
                            tl::enums::BotInlineResult::BotInlineMediaResult(r) => {
                                (r.title.clone(), r.description.clone(), r.r#type.clone())
                            }
                        };
                        out.push(serde_json::json!({
                            "index": out.len() + 1,
                            "id": result.id(),
                            "title": title,
                            "description": description,
                            "type": kind,
                            "bot": param(&params, 0),
                            "query": query,
                        }));
                        if out.len() >= 50 {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(e) => return Err(format!("inline_query: {e}")),
                }
            }
            Ok(serde_json::Value::Array(out))
        }
        "inline_click" | "inline_send" => {

            let chat = resolve_chat_value(state, param(&params, 0)).await?;
            let (bot_value, query, want_id, want_index) = if call.method == "inline_click" {
                let r = param(&params, 1);
                (
                    r.get("bot").cloned().unwrap_or(serde_json::Value::Null),
                    r.get("query")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    r.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()),
                    r.get("index").and_then(|v| v.as_i64()).unwrap_or(1),
                )
            } else {
                (
                    param(&params, 1).clone(),
                    param_str(&params, 2),
                    None,
                    param_i64(&params, 3, 1),
                )
            };
            let bot = resolve_chat_value(state, &bot_value).await?;
            let mut iter = client.inline_query(bot, &query).peer(chat);
            let mut index = 0i64;
            loop {
                match iter.next().await {
                    Ok(Some(result)) => {
                        index += 1;
                        let chosen = match &want_id {
                            Some(id) => result.id() == id,
                            None => index == want_index,
                        };
                        if chosen {
                            result.send(chat).await.map_err(|e| e.to_string())?;
                            return Ok(serde_json::json!(true));
                        }
                    }
                    Ok(None) => {
                        return Err(format!(
                            "inline result not found (bot returned {index} results)"
                        ))
                    }
                    Err(e) => return Err(format!("inline_query: {e}")),
                }
            }
        }
        "download_media" => {
            let chat = resolve_chat_value(state, param(&params, 0)).await?;
            let id = param_i64(&params, 1, 0) as i32;
            let msgs = client
                .get_messages_by_id(chat, &[id])
                .await
                .map_err(|e| e.to_string())?;
            let msg = msgs
                .into_iter()
                .next()
                .flatten()
                .ok_or("message not found")?;
            let (_, _, ext) = media_info(&msg);
            let name = param(&params, 2)
                .as_str()
                .map(|f| f.rsplit('/').next().unwrap_or("media").to_string())
                .filter(|f| !f.is_empty())
                .unwrap_or_else(|| {
                    format!(
                        "media_{}_{}{}",
                        chat.id.bot_api_dialog_id().unwrap_or(0),
                        id,
                        if ext.is_empty() { ".bin" } else { &ext }
                    )
                });
            let dir = state.work_dir.join("downloads");
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let path = dir.join(&name);
            match msg.download_media(&path).await {
                Ok(true) => {}
                Ok(false) => return Err("message has no downloadable media".to_string()),
                Err(e) => return Err(format!("download_media: {e}")),
            }
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            if size > 50 * 1024 * 1024 {
                let _ = std::fs::remove_file(&path);
                return Err("downloaded media larger than 50 MiB, removed".to_string());
            }
            Ok(serde_json::json!({
                "path": format!("downloads/{name}"),
                "size": size,
            }))
        }
        "reupload_media" => {

            let dest = resolve_chat_value(state, param(&params, 0)).await?;
            let from = resolve_chat_value(state, param(&params, 1)).await?;
            let id = param_i64(&params, 2, 0) as i32;
            let filename = param(&params, 3)
                .as_str()
                .map(|f| f.rsplit('/').next().unwrap_or("media").to_string())
                .filter(|f| !f.is_empty())
                .unwrap_or_else(|| "media.bin".to_string());
            let caption = param_str(&params, 4);
            let msgs = client
                .get_messages_by_id(from, &[id])
                .await
                .map_err(|e| e.to_string())?;
            let msg = msgs
                .into_iter()
                .next()
                .flatten()
                .ok_or("message not found")?;
            let dir = state.work_dir.join("downloads");
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let path = dir.join(format!(".reupload-{}-{filename}", std::process::id()));
            let result = async {
                match msg.download_media(&path).await {
                    Ok(true) => {}
                    Ok(false) => return Err("message has no downloadable media".to_string()),
                    Err(e) => return Err(format!("download_media: {e}")),
                }
                let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                if size > 50 * 1024 * 1024 {
                    return Err("media larger than 50 MiB, refusing".to_string());
                }
                let uploaded = client.upload_file(&path).await.map_err(|e| e.to_string())?;
                let lower = filename.to_lowercase();
                let input = if lower.ends_with(".jpg")
                    || lower.ends_with(".jpeg")
                    || lower.ends_with(".png")
                    || lower.ends_with(".webp")
                {
                    input_html(&caption).photo(uploaded)
                } else {
                    input_html(&caption).document(uploaded)
                };
                let sent = client
                    .send_message(dest, input)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok::<i32, String>(sent.id())
            }
            .await;
            let _ = std::fs::remove_file(&path);
            Ok(serde_json::json!(result?))
        }
        "mute" | "unmute" | "ban" | "unban" | "kick" => {
            let chat = resolve_chat_value(state, param(&params, 0)).await?;
            let user = resolve_user_ref(state, chat, param(&params, 1)).await?;
            match call.method.as_str() {
                "kick" => client
                    .kick_participant(chat, user)
                    .await
                    .map_err(|e| e.to_string())?,
                "unmute" | "unban" => client
                    .set_banned_rights(chat, user)
                    .await
                    .map_err(|e| e.to_string())?,
                "mute" => {
                    let minutes = param_i64(&params, 2, 60);
                    let mut builder = client
                        .set_banned_rights(chat, user)
                        .send_messages(false)
                        .send_media(false)
                        .send_stickers(false)
                        .send_gifs(false)
                        .send_polls(false);
                    if minutes > 0 {
                        builder = builder.duration(Duration::from_secs((minutes * 60) as u64));
                    }
                    builder.await.map_err(|e| e.to_string())?;
                }
                _ => {
                    let days = param_i64(&params, 2, 0);
                    let mut builder = client.set_banned_rights(chat, user).view_messages(false);
                    if days > 0 {
                        builder =
                            builder.duration(Duration::from_secs((days * 86400) as u64));
                    }
                    builder.await.map_err(|e| e.to_string())?;
                }
            }
            Ok(serde_json::json!(true))
        }
        "invite" => {
            let chat = resolve_chat_value(state, param(&params, 0)).await?;
            let user = resolve_user_ref(state, chat, param(&params, 1)).await?;
            client
                .invoke(&tl::functions::channels::InviteToChannel {
                    channel: chat.into(),
                    users: vec![user.into()],
                })
                .await
                .map_err(|e| e.to_string())?;
            Ok(serde_json::json!(true))
        }
        "report_spam" => {
            let peer = resolve_chat_value(state, param(&params, 0)).await?;
            client
                .invoke(&tl::functions::messages::ReportSpam {
                    peer: peer.into(),
                })
                .await
                .map_err(|e| e.to_string())?;
            Ok(serde_json::json!(true))
        }
        "block" | "unblock" => {
            let peer = resolve_chat_value(state, param(&params, 0)).await?;
            if call.method == "block" {
                client
                    .invoke(&tl::functions::contacts::Block {
                        my_stories_from: false,
                        id: peer.into(),
                    })
                    .await
                    .map_err(|e| e.to_string())?;
            } else {
                client
                    .invoke(&tl::functions::contacts::Unblock {
                        my_stories_from: false,
                        id: peer.into(),
                    })
                    .await
                    .map_err(|e| e.to_string())?;
            }
            Ok(serde_json::json!(true))
        }
        "join_chat" => {
            let target = param_str(&params, 0);
            if target.contains("t.me/+") || target.contains("joinchat/") {
                let hash = target
                    .rsplit('/')
                    .next()
                    .unwrap_or_default()
                    .trim_start_matches('+')
                    .to_string();
                client
                    .invoke(&tl::functions::messages::ImportChatInvite { hash })
                    .await
                    .map_err(|e| e.to_string())?;
                return Ok(serde_json::json!(true));
            }
            let peer = resolve_chat_value(state, param(&params, 0)).await?;
            client.join_chat(peer).await.map_err(|e| e.to_string())?;
            Ok(serde_json::json!(true))
        }
        "leave_chat" => {
            let chat = resolve_chat_value(state, param(&params, 0)).await?;
            match chat.id.kind() {
                PeerKind::Channel => {
                    client
                        .invoke(&tl::functions::channels::LeaveChannel {
                            channel: chat.into(),
                        })
                        .await
                        .map_err(|e| e.to_string())?;
                }
                PeerKind::Chat => {
                    let me = client.get_me().await.map_err(|e| e.to_string())?;
                    let me_ref = me
                        .to_ref()
                        .await
                        .ok()
                        .flatten()
                        .ok_or("own peer ref unknown")?;
                    client
                        .invoke(&tl::functions::messages::DeleteChatUser {
                            chat_id: chat.into(),
                            user_id: me_ref.into(),
                            revoke_history: false,
                        })
                        .await
                        .map_err(|e| e.to_string())?;
                }
                _ => return Err("leave_chat: not a group/channel".to_string()),
            }
            Ok(serde_json::json!(true))
        }
        other => Err(format!("unknown tg method {other}")),
    }
}

fn prompt(label: &str) -> Result<String> {
    print!("{label}");
    std::io::stdout().flush().ok();
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim().to_string())
}

fn download(url: &str) -> Result<Vec<u8>> {
    let resp = ureq::get(url)
        .timeout(Duration::from_secs(30))
        .call()
        .with_context(|| format!("download {url}"))?;
    let mut buf = Vec::new();
    use std::io::Read;
    resp.into_reader()
        .take(1024 * 1024 + 1)
        .read_to_end(&mut buf)?;
    if buf.len() > 1024 * 1024 {
        anyhow::bail!("module file is larger than 1 MiB, refusing");
    }
    Ok(buf)
}

fn sanitize_name(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect()
}

async fn handle_dlm(state: &State, msg: &grammers_client::update::Message, url: &str) {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        edit_html(state, msg, format!("{} <b>Вы должны указать ссылку на .lua или .py модуль</b>", cem(5210952531676504517, "🚫"))).await;
        return;
    }
    edit_html(state, msg, format!("⏳ <b>Загружаю модуль:</b> <code>{}</code>", esc(url))).await;
    let url_owned = url.to_string();
    let data = match tokio::task::spawn_blocking(move || download(&url_owned)).await {
        Ok(Ok(d)) => d,
        Ok(Err(e)) => {
            edit_html(state, msg, format!("{} <b>Не удалось скачать модуль:</b> <code>{}</code>", cem(5210952531676504517, "🚫"), esc(&format!("{e:#}")))).await;
            return;
        }
        Err(e) => {
            edit_html(state, msg, format!("{} <b>Ошибка загрузки:</b> <code>{}</code>", cem(5210952531676504517, "🚫"), esc(&e.to_string()))).await;
            return;
        }
    };
    let filename = url
        .split('?')
        .next()
        .unwrap_or(url)
        .rsplit('/')
        .next()
        .unwrap_or("module")
        .to_string();
    install_module(state, msg, &filename, data).await;
}


async fn handle_dlm_reply(state: &State, msg: &grammers_client::update::Message) {
    let replied = match msg.get_reply().await {
        Ok(Some(m)) => m,
        Ok(None) => {
            edit_html(state, msg, format!("{} <b>Вы должны указать ссылку на модуль или ответить командой .dlm на файл .lua/.py</b>", cem(5210952531676504517, "🚫"))).await;
            return;
        }
        Err(e) => {
            edit_html(state, msg, format!("{} <b>Не удалось получить сообщение с файлом:</b> <code>{}</code>", cem(5210952531676504517, "🚫"), esc(&e.to_string()))).await;
            return;
        }
    };

    let (filename, size) = match &replied.raw {
        tl::enums::Message::Message(m) => match &m.media {
            Some(tl::enums::MessageMedia::Document(doc)) => match &doc.document {
                Some(tl::enums::Document::Document(d)) => {
                    let name = d.attributes.iter().find_map(|a| match a {
                        tl::enums::DocumentAttribute::Filename(f) => Some(f.file_name.clone()),
                        _ => None,
                    });
                    (name, Some(d.size))
                }
                _ => (None, None),
            },
            _ => (None, None),
        },
        _ => (None, None),
    };
    let Some(filename) = filename else {
        edit_html(state, msg, format!("{} <b>В сообщении, на которое вы ответили, нет файла модуля</b>", cem(5210952531676504517, "🚫"))).await;
        return;
    };
    if let Some(size) = size {
        if size > 1024 * 1024 {
            edit_html(state, msg, format!("{} <b>Файл модуля больше 1 МиБ, отказываюсь</b>", cem(5210952531676504517, "🚫"))).await;
            return;
        }
    }
    edit_html(state, msg, format!("⏳ <b>Загружаю модуль:</b> <code>{}</code>", esc(&filename))).await;
    let tmp = state
        .cfg
        .modules_dir
        .join(format!(".dlm-download-{}", msg.id()));
    if let Err(e) = std::fs::create_dir_all(&state.cfg.modules_dir) {
        edit_html(state, msg, format!("{} <b>Не удалось создать папку модулей:</b> <code>{}</code>", cem(5210952531676504517, "🚫"), esc(&e.to_string()))).await;
        return;
    }


    let mut data: Vec<u8> = Vec::new();
    for attempt in 0..8 {


        let fresh = msg.get_reply().await.ok().flatten();
        let target = fresh.as_ref().unwrap_or(&replied);
        match target.download_media(&tmp).await {
            Ok(true) => {
                data = std::fs::read(&tmp).unwrap_or_default();
                if !data.is_empty() {
                    break;
                }
                warn!(attempt, "dlm download returned empty file, retrying");
            }
            Ok(false) => break,
            Err(e) => {
                warn!(attempt, "dlm download failed: {e}");
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    let _ = std::fs::remove_file(&tmp);
    if data.is_empty() {
        edit_html(state, msg, format!("{} <b>Не удалось скачать файл модуля</b>", cem(5210952531676504517, "🚫"))).await;
        return;
    }
    if data.len() > 1024 * 1024 {
        edit_html(state, msg, format!("{} <b>Файл модуля больше 1 МиБ, отказываюсь</b>", cem(5210952531676504517, "🚫"))).await;
        return;
    }
    install_module(state, msg, &filename, data).await;
}


async fn install_module(
    state: &State,
    msg: &grammers_client::update::Message,
    filename: &str,
    data: Vec<u8>,
) {
    let (stem, ext) = match filename.rsplit_once('.') {
        Some((s, e)) => (sanitize_name(s), e.to_lowercase()),
        None => (sanitize_name(filename), String::new()),
    };
    if stem.is_empty() {
        edit_html(state, msg, format!("{} <b>Не удалось определить имя модуля</b>", cem(5210952531676504517, "🚫"))).await;
        return;
    }
    info!(
        filename = %filename,
        bytes = data.len(),
        first_line = %String::from_utf8_lossy(&data).lines().next().unwrap_or(""),
        "dlm install"
    );
    let mut converted_from_py = false;
    let lua_source = match ext.as_str() {
        "lua" => match String::from_utf8(data) {
            Ok(s) => s,
            Err(_) => {
                edit_html(state, msg, format!("{} <b>.lua модуль не в UTF-8</b>", cem(5210952531676504517, "🚫"))).await;
                return;
            }
        },
        "py" => {
            let source = match String::from_utf8(data) {
                Ok(s) => s,
                Err(_) => {
                    edit_html(state, msg, format!("{} <b>.py модуль не в UTF-8</b>", cem(5210952531676504517, "🚫"))).await;
                    return;
                }
            };
            match pytranslate::translate_py(&source) {
                Ok(t) => {
                    converted_from_py = true;
                    t.lua
                }
                Err(e) => {
                    warn!(filename = %filename, "dlm py translate rejected: {e:#}");
                    edit_html(state, msg,
                        format!(
                            "{} <b>Этот Python-модуль нельзя честно перевести:</b> <code>{}</code>\nПоддерживаются простые модули Hikka/Heroku (текст, аргументы, HTTP, настройки).",
                            cem(5210952531676504517, "🚫"),
                            esc(&format!("{e:#}"))
                        ),
                    )
                    .await;
                    return;
                }
            }
        }
        _ => {
            edit_html(state, msg,
                format!(
                    "{} <b>Неподдерживаемое расширение</b> <code>.{}</code> <b>(нужен .lua или .py)</b>",
                    cem(5210952531676504517, "🚫"),
                    esc(&ext)
                ),
            )
            .await;
            return;
        }
    };
    if let Err(e) = std::fs::create_dir_all(&state.cfg.modules_dir) {
        edit_html(state, msg, format!("{} <b>Не удалось создать папку модулей:</b> <code>{}</code>", cem(5210952531676504517, "🚫"), esc(&e.to_string()))).await;
        return;
    }
    let path = state.cfg.modules_dir.join(format!("{stem}.lua"));

    let tmp = state.cfg.modules_dir.join(format!(".{stem}.lua.tmp"));
    if let Err(e) = std::fs::write(&tmp, &lua_source).and_then(|_| std::fs::rename(&tmp, &path)) {
        edit_html(state, msg, format!("{} <b>Не удалось сохранить модуль:</b> <code>{}</code>", cem(5210952531676504517, "🚫"), esc(&e.to_string()))).await;
        return;
    }
    match state.modules.load(path.clone()).await {
        Ok((cmds, index, ready_actions, has_watchers)) => {
            state.set_module_index(index);
            state
                .has_watchers
                .store(has_watchers, std::sync::atomic::Ordering::Relaxed);
            execute_actions(state, Some(msg), ready_actions).await;
            let p = state.cfg.prefix.clone();
            let list = if cmds.is_empty() {
                "watcher/client_ready".to_string()
            } else {
                cmds.iter()
                    .map(|c| format!("{p}{c}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            if converted_from_py {
                edit_html(state, msg, format!("{} <b>Модуль успешно сконвертирован из Python в Lua и загружен</b> <code>{}</code><b>:</b> <code>{}</code>", cem(5920515922505765329, "⚡️"), esc(&stem), esc(&list))).await;
            } else {
                edit_html(state, msg, format!("✅ <b>Модуль</b> <code>{}</code> <b>загружен:</b> <code>{}</code>", esc(&stem), esc(&list))).await;
            }
        }
        Err(e) => {
            let _ = std::fs::remove_file(&path);
            edit_html(state, msg, format!("{} <b>Модуль не загрузился:</b> <code>{}</code>", cem(5210952531676504517, "🚫"), esc(&e))).await;
        }
    }
}


fn help_text(state: &State) -> String {
    let index = state.module_index.lock().unwrap().clone();
    let total = index.len() + 1 + BUILTIN_MODULES.len();

    let mut out = format!(
        "{} <b>{total} модулей доступно, 0 скрыто:</b>\n<blockquote>{} <code>Core</code>: ( ping | info | help | modules | unload | dlm | restart | setup | settings )",
        cem(5246701816518843050, "⭐"),
        cem(5238035813761069618, "◼️")
    );
    for (name, cmds) in BUILTIN_MODULES {
        out.push_str(&format!("\n{} <code>{name}</code>: ( {cmds} )", cem(5238035813761069618, "◼️")));
    }
    for (name, commands) in &index {
        let cmds = commands.join(" | ");
        out.push_str(&format!(
            "\n{} <code>{}</code>: ( {} )",
            cem(5238160913273502720, "⚫"),
            esc(name),
            esc(&cmds)
        ));
    }
    out.push_str("</blockquote>");
    out
}

async fn handle_command(state: &State, msg: grammers_client::update::Message) {
    let text = msg.text().to_string();
    let prefix = setting_prefix(state);
    let Some(rest) = text.strip_prefix(&prefix) else {
        return;
    };
    let mut parts = rest.splitn(2, char::is_whitespace);
    let cmd = parts.next().unwrap_or("").to_lowercase();
    let args = parts.next().unwrap_or("").trim().to_string();


    if msg.date().as_second() < state.started_unix - 5 {
        debug!(cmd = %cmd, "ignoring stale command from catch-up");
        return;
    }


    {
        let now = Instant::now();
        let suspended = state
            .api_suspend_until
            .lock()
            .unwrap()
            .map(|u| now < u)
            .unwrap_or(false);
        let protection_on = db_get(state, "api_protection", "enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let mut times = state.cmd_times.lock().unwrap();
        times.retain(|t| now.duration_since(*t) < Duration::from_secs(60));
        if protection_on && !suspended && times.len() >= setting_rate_limit(state) {
            warn!(cmd = %cmd, "rate limit: command dropped");
            return;
        }
        times.push(now);
    }
    info!(cmd = %cmd, "handling command");
    let p = prefix.clone();
    match cmd.as_str() {
        "ping" => {
            let t0 = Instant::now();
            edit_html(state, &msg, format!("{} <b>𝙿𝚒𝚗𝚐:</b> <code>...</code>", cem(5920515922505765329, "⚡️"))).await;
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            *state.last_ping_ms.lock().unwrap() = Some(ms);
            let placeholder = state
                .modules
                .placeholder("ping_emoji", serde_json::json!({"ping": ms}))
                .await
                .unwrap_or_default();
            edit_html(state, &msg,
                format!(
                    "{} <b>𝙿𝚒𝚗𝚐:</b> <code>{ms:.3} 𝚖𝚜</code>{}\n{} <b>𝚄𝚙𝚝𝚒𝚖𝚎:</b> <code>{}</code>",
                    cem(5920515922505765329, "⚡️"),
                    if placeholder.is_empty() {
                        String::new()
                    } else {
                        format!(" {placeholder}")
                    },
                    cem(5900104897885376843, "🕓"),
                    fmt_uptime_hms(state.started.elapsed())
                ),
            )
            .await;
        }
        "info" => {


            let names = state.module_names();
            let mods = if names.is_empty() {
                "0".to_string()
            } else {
                format!("{} ({})", names.len(), names.join(", "))
            };
            let ping = state
                .last_ping_ms
                .lock()
                .unwrap()
                .map(|ms| format!("{ms:.2}"))
                .unwrap_or_else(|| "—".to_string());
            let t0 = Instant::now();
            edit_html(state, &msg,
                format!(
                    "<code>ElysRust {VERSION}</code>\n━━━━━━━━━━━━━━━━━━━\nHost: <code>VDS</code>\nOS: <code>{}</code>\nLoad: <code>{:.2}%</code>\nRAM: <code>{:.1} MB</code>\nUptime: <code>{}</code>\nPing: <code>{ping}</code>\nModules: <code>{}</code>\n━━━━━━━━━━━━━━━━━━━",
                    esc(&os_name()),
                    load_pct(),
                    rss_mb(),
                    fmt_uptime_hms(state.started.elapsed()),
                    esc(&mods)
                ),
            )
            .await;
            *state.last_ping_ms.lock().unwrap() =
                Some(t0.elapsed().as_secs_f64() * 1000.0);
        }
        "help" => {
            let out = help_text(state);
            edit_html(state, &msg, out).await;
        }
        "modules" => {
            let out = help_text(state);
            edit_html(state, &msg, out).await;
        }
        "unload" => {
            if args.is_empty() {
                edit_html(state, &msg, format!("{} <b>Вы должны указать аргументы</b>", cem(5210952531676504517, "🚫"))).await;
            } else if {
                let (removed, index, has_watchers) =
                    state.modules.unload(args.clone()).await;
                if removed {
                    state.set_module_index(index);
                    state
                        .has_watchers
                        .store(has_watchers, std::sync::atomic::Ordering::Relaxed);
                }
                removed
            } {
                edit_html(state, &msg,
                    format!("✅ <b>Модуль</b> <code>{}</code> <b>выгружен</b> (файл остался в папке модулей)", esc(&args)),
                )
                .await;
            } else {
                edit_html(state, &msg,
                    format!("{} <b>Модуль</b> <code>{}</code> <b>не загружен</b>", cem(5210952531676504517, "🚫"), esc(&args)),
                )
                .await;
            }
        }
        "dlm" => {
            let passed = db_get(state, "loader_restrictor", "passed")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if !passed {
                edit_html(state, &msg, "⚠️ <b>Предупреждение LoaderRestrictor</b>\nТы устанавливаешь сторонний модуль. Он получит полный доступ к твоему аккаунту и серверу и сможет делать всё то же, что ты сам в Telegram.\n<b>Ответственность за установленный модуль несёшь только ты.</b> Разработчики ElysRust не отвечают за то, что модуль натворит, если ты поставишь какую-то херню.\nЕсли понимаешь и принимаешь — подтверди: <code>.verify confirm</code>\nСпрашиваем один раз, дальше не будем.".into()).await;
            } else if args.is_empty() {

                handle_dlm_reply(state, &msg).await;
            } else {
                handle_dlm(state, &msg, &args).await;
            }
        }
        "restart" => {
            edit_html(state, &msg, "🔄 <b>Перезапуск ElysRust...</b>".into()).await;
            let exe = match std::env::current_exe() {
                Ok(e) => e,
                Err(e) => {
                    error!("restart: current_exe failed: {e}");
                    return;
                }
            };
            use std::os::unix::process::CommandExt;
            let err = std::process::Command::new(&exe)
                .args(&state.args[1..])
                .exec();
            error!("restart: exec failed: {err}");
            edit_html(state, &msg, format!("{} <b>Перезапуск не удался:</b> <code>{}</code>", cem(5210952531676504517, "🚫"), esc(&err.to_string()))).await;
        }
        "setup" => {
            edit_html(state, &msg, "⏳ <b>Настраиваю свою инфраструктуру:</b> бот через BotFather, форум, топик Backups, папка...".into()).await;
            match run_setup(state).await {
                Ok(text) => edit_html(state, &msg, format!("✅ <b>Готово.</b> {}", esc(&text))).await,
                Err(e) => edit_html(state, &msg, format!("❌ <b>Настройка не удалась:</b> <code>{}</code>", esc(&e))).await,
            }
        }
        "settings" => {
            let parts: Vec<&str> = args.split_whitespace().collect();
            match parts.first().map(|x| x.to_lowercase()).as_deref() {
                Some("prefix") if parts.len() >= 2 => {
                    db_set(state, "settings", "prefix", serde_json::json!(parts[1]));
                    edit_html(state, &msg, format!("✅ <b>Префикс:</b> <code>{}</code>", esc(parts[1]))).await;
                }
                Some("rate") if parts.len() >= 2 => {
                    match parts[1].parse::<u64>() {
                        Ok(v) if (1..=1000).contains(&v) => {
                            db_set(state, "settings", "rate_limit", serde_json::json!(v));
                            edit_html(state, &msg, format!("✅ <b>Rate limit:</b> <code>{v} команд/мин</code>")).await;
                        }
                        _ => edit_html(state, &msg, "❌ <b>Формат:</b> <code>.settings rate 30</code>".into()).await,
                    }
                }
                Some("backup") if parts.len() >= 2 => {
                    match parts[1].parse::<i64>() {
                        Ok(h) if (0..200).contains(&h) => {
                            db_set(state, "backup", "period", serde_json::json!(h * 3600));
                            db_set(state, "backup", "last_backup", serde_json::json!(now_unix()));
                            edit_html(state, &msg, if h == 0 { "✅ <b>Автобэкап выключен.</b>".into() } else { format!("✅ <b>Автобэкап каждые {h} ч.</b>") }).await;
                        }
                        _ => edit_html(state, &msg, "❌ <b>Формат:</b> <code>.settings backup 24</code> (часы, 0 = выключить)".into()).await,
                    }
                }
                _ => {
                    let infra = infra_of(state);
                    let period = db_get(state, "backup", "period").and_then(|v| v.as_i64()).unwrap_or(0);
                    edit_html(state, &msg, format!(
                        "⚙️ <b>Настройки ElysRust</b>\nПрефикс: <code>{}</code> (<code>.settings prefix .</code>)\nЗащита: команды только владельца, чужие игнорируются\nRate limit: <code>{} команд/мин</code>, защита {} (<code>.settings rate 30</code>, <code>.api_fw_protection</code>)\nАвто-бэкап: <code>{}</code> (<code>.settings backup 24</code>)\nСвой бот: <code>{}</code>\nФорум бэкапов: <code>{}</code>\nПапка: <code>{}</code>\nНастройка своей инфраструктуры: <code>.setup</code>",
                        esc(&setting_prefix(state)),
                        setting_rate_limit(state),
                        if db_get(state, "api_protection", "enabled").and_then(|v| v.as_bool()).unwrap_or(true) { "включена" } else { "выключена" },
                        if period > 0 { format!("каждые {} ч", period / 3600) } else { "выключен".into() },
                        esc(infra.bot_username.as_deref().unwrap_or(if infra.own { "?" } else { "legacy из config" })),
                        infra.forum_channel_id.map(|f| f.to_string()).unwrap_or_else(|| "не настроен".into()),
                        infra.folder_id.map(|f| f.to_string()).unwrap_or_else(|| "—".into())
                    )).await;
                }
            }
        }
        "autofarm" => cmd_autofarm(state, &msg, &args).await,
        "deleteallsms" => cmd_deleteallsms(state, &msg, &args).await,
        "stats" => cmd_stats(state, &msg).await,
        "backupdb" | "backupmods" | "backupall" => {
            let kind = match cmd.as_str() {
                "backupdb" => "db",
                "backupmods" => "mods",
                _ => "all",
            };
            edit_html(state, &msg, "⏳ <b>Делаю бэкап в форум...</b>".into()).await;
            match do_backup(state, kind).await {
                Ok(link) => {
                    edit_html(state, &msg, format!("✅ <b>Бэкап отправлен в форум Backups:</b> <code>{}</code>", esc(&link))).await
                }
                Err(e) => {
                    edit_html(state, &msg, format!("{} <b>Бэкап не удался:</b> <code>{}</code>", cem(5210952531676504517, "🚫"), esc(&e))).await
                }
            }
        }
        "set_backup_period" => {
            match args.trim().parse::<i64>() {
                Ok(h) if (0..200).contains(&h) => {
                    db_set(state, "backup", "period", serde_json::json!(h * 3600));
                    db_set(state, "backup", "last_backup", serde_json::json!(now_unix()));
                    if h == 0 {
                        edit_html(state, &msg, "✅ <b>Автобэкап выключен.</b>".into()).await;
                    } else {
                        edit_html(state, &msg, format!("✅ <b>Автобэкап каждые {h} ч.</b>")).await;
                    }
                }
                _ => edit_html(state, &msg, "❌ <b>Формат:</b> <code>.set_backup_period часы</code> (0 = выключить)".into()).await,
            }
        }
        "update" => {
            let sha = option_env!("ELYS_GIT_SHA").unwrap_or("unknown");
            if args.trim() == "apply" {
                let exe = std::env::current_exe().unwrap_or_default();
                let new = exe.with_extension("new");
                if new.exists() {
                    let bak = exe.with_extension("bak");
                    let _ = std::fs::copy(&exe, &bak);
                    match std::fs::rename(&new, &exe) {
                        Ok(()) => {
                            edit_html(state, &msg, "🔄 <b>Новый бинарник применён, перезапуск...</b> (откат: <code>.rollback</code>)".into()).await;
                            use std::os::unix::process::CommandExt;
                            let err = std::process::Command::new(&exe).args(&state.args[1..]).exec();
                            edit_html(state, &msg, format!("❌ <b>exec не удался:</b> <code>{}</code>", esc(&err.to_string()))).await;
                        }
                        Err(e) => edit_html(state, &msg, format!("❌ <b>Не удалось применить:</b> <code>{}</code>", esc(&e.to_string()))).await,
                    }
                } else {
                    edit_html(state, &msg, "ℹ️ <b>Рядом с бинарником нет elys-rust.new.</b> Сборка приватная (Actions-артефакт ветки elys-rust), авто-скачивание требует GitHub-токен — его в конфиг не тащим. Положи новый бинарник как <code>elys-rust.new</code> и запусти <code>.update apply</code>.".into()).await;
                }
            } else {
                edit_html(state, &msg, format!("⚡️ <b>ElysRust {VERSION}</b>\nКоммит сборки: <code>{}</code>\nПроверка новой версии: приватная ветка <code>elys-rust</code> в tgai, артефакт Actions. Применение: <code>.update apply</code> (нужен elys-rust.new рядом), откат: <code>.rollback</code>.", esc(&sha.chars().take(10).collect::<String>()))).await;
            }
        }
        "rollback" => {
            let exe = std::env::current_exe().unwrap_or_default();
            let bak = exe.with_extension("bak");
            if bak.exists() {
                let cur = exe.with_extension("new");
                let _ = std::fs::copy(&exe, &cur);
                match std::fs::copy(&bak, &exe) {
                    Ok(_) => {
                        edit_html(state, &msg, "🔄 <b>Откат на .bak, перезапуск...</b>".into()).await;
                        use std::os::unix::process::CommandExt;
                        let err = std::process::Command::new(&exe).args(&state.args[1..]).exec();
                        edit_html(state, &msg, format!("❌ <b>exec не удался:</b> <code>{}</code>", esc(&err.to_string()))).await;
                    }
                    Err(e) => edit_html(state, &msg, format!("❌ <b>Откат не удался:</b> <code>{}</code>", esc(&e.to_string()))).await,
                }
            } else {
                edit_html(state, &msg, "ℹ️ <b>elys-rust.bak не найден.</b>".into()).await;
            }
        }
        "security" | "ownerlist" => {
            let owner = state.cfg.owner_id.or(state.self_bare_id).unwrap_or(0);
            edit_html(state, &msg, format!("🛡 <b>ElysSecurity:</b> команды выполняет только владелец <code>{owner}</code> (свои исходящие сообщения). Чужие команды игнорируются, sudo/публичных прав нет — как bounding_mask=OWNER в оригинале. Бот-помощник и инлайн — тоже только владелец.")).await;
        }
        "verify" | "quiz" => {
            if args.trim() == "confirm" {
                db_set(state, "loader_restrictor", "passed", serde_json::json!(true));
                edit_html(state, &msg, "✅ <b>LoaderRestrictor пройден, установка модулей разблокирована.</b>".into()).await;
            } else {
                let passed = db_get(state, "loader_restrictor", "passed").and_then(|v| v.as_bool()).unwrap_or(false);
                edit_html(state, &msg, format!("🔒 <b>LoaderRestrictor:</b> passed=<code>{passed}</code>\nСторонний модуль может всё то же, что ты в Telegram, и имеет доступ к файлам сервера; вредоносный модуль может действовать незаметно. Подтверждение: <code>.verify confirm</code>")).await;
            }
        }
        "api_fw_protection" => {
            let cur = db_get(state, "api_protection", "enabled").and_then(|v| v.as_bool()).unwrap_or(true);
            db_set(state, "api_protection", "enabled", serde_json::json!(!cur));
            edit_html(state, &msg, format!("🛡 <b>APIRatelimiter:</b> {}", if !cur { "включён (30 команд/мин)" } else { "выключен" })).await;
        }
        "suspend_api_protect" => {
            let secs: u64 = args.trim().parse().unwrap_or(60);
            *state.api_suspend_until.lock().unwrap() = Some(Instant::now() + Duration::from_secs(secs));
            edit_html(state, &msg, format!("🛡 <b>Rate limit приостановлен на {secs}с.</b>")).await;
        }
        _ => {

            let ctx = build_command_context(&msg, args.clone()).await;
            if let Some((mod_name, result)) = state.modules.run(cmd.clone(), ctx).await {
                match result {
                    Ok(actions) => execute_actions(state, Some(&msg), actions).await,
                    Err(e) => {
                        error!("module {mod_name} command {cmd} failed: {e}");
                        edit_html(state, &msg, format!("{} <b>Ошибка модуля</b> <code>{}</code><b>:</b> <code>{}</code>", cem(5210952531676504517, "🚫"), esc(&mod_name), esc(&e))).await
                    }
                }
            }

        }
    }
}

fn update_variant(update: &Update) -> &'static str {
    match update {
        Update::NewMessage(_) => "NewMessage",
        Update::MessageEdited(_) => "MessageEdited",
        Update::MessageDeleted(_) => "MessageDeleted",
        Update::CallbackQuery(_) => "CallbackQuery",
        Update::InlineQuery(_) => "InlineQuery",
        Update::InlineSend(_) => "InlineSend",
        Update::Raw(_) => "Raw",
        _ => "other",
    }
}

async fn run(cfg: Config, args: Vec<String>) -> Result<()> {
    if let Some(parent) = cfg.session_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).ok();
        }
    }

    let session = Arc::new(
        SqliteSession::open(&cfg.session_path)
            .await
            .with_context(|| format!("open session {}", cfg.session_path.display()))?,
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(
            &cfg.session_path,
            std::fs::Permissions::from_mode(0o600),
        );
    }
    let SenderPool {
        runner,
        updates,
        handle,
    } = SenderPool::new(Arc::clone(&session), cfg.api_id);
    let client = Client::new(handle.clone());
    let pool_task = tokio::spawn(runner.run());

    if !client.is_authorized().await? {
        info!("not authorized, interactive login");
        let phone = prompt("Phone (international format): ")?;
        let token = client.request_login_code(&phone, &cfg.api_hash).await?;
        let code = prompt("Login code: ")?;
        match client.sign_in(&token, &code).await {
            Ok(_) => {}
            Err(SignInError::PasswordRequired(pw_token)) => {
                let hint = pw_token.hint().unwrap_or("none");
                let password = prompt(&format!("2FA password (hint: {hint}): "))?;
                client.check_password(pw_token, password.trim()).await?;
            }
            Err(e) => anyhow::bail!("sign-in failed: {e}"),
        }
        info!("signed in");
    }

    let work_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let db_path = work_dir.join("db.json");
    std::fs::create_dir_all(&cfg.modules_dir).ok();



    let (bridge_tx, mut bridge_rx) = tokio::sync::mpsc::unbounded_channel::<(
        TgCall,
        std::sync::mpsc::Sender<std::result::Result<serde_json::Value, String>>,
    )>();
    let bridge: modules::Bridge = Arc::new(move |call: TgCall| {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        bridge_tx
            .send((call, reply_tx))
            .map_err(|_| "telegram bridge is down".to_string())?;
        reply_rx
            .recv_timeout(Duration::from_secs(120))
            .map_err(|_| "telegram bridge timed out (120s)".to_string())?
    });
    let (actions_tx, mut actions_rx) =
        tokio::sync::mpsc::unbounded_channel::<Vec<Action>>();
    let host = Host {
        db_path: db_path.clone(),
        work_dir: work_dir.clone(),
        bridge: Some(bridge),
    };
    let (module_handle, initial_index, load_errors, initial_watchers) =
        spawn_module_thread(cfg.modules_dir.clone(), host, actions_tx);
    for err in load_errors {
        warn!("module load error: {err}");
    }


    let (self_peer_id, self_bare_id) = match client.get_me().await {
        Ok(me) => (Some(me.id()), me.id().bot_api_dialog_id()),
        Err(e) => {
            warn!("get_me failed, Saved Messages commands may not work: {e}");
            (None, None)
        }
    };
    let started_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let infra_path = work_dir.join("infra.toml");
    let initial_infra = load_infra(&infra_path, &cfg);
    let state = State {
        cfg: Arc::new(cfg),
        client: client.clone(),
        modules: module_handle,
        module_index: Arc::new(std::sync::Mutex::new(initial_index)),
        db_path,
        started: Instant::now(),
        started_unix,
        args: Arc::new(args),
        peers: Arc::new(std::sync::Mutex::new(HashMap::new())),
        farms: Arc::new(std::sync::Mutex::new(HashMap::new())),
        cmd_times: Arc::new(std::sync::Mutex::new(Vec::new())),
        api_suspend_until: Arc::new(std::sync::Mutex::new(None)),
        self_bare_id,
        infra: Arc::new(std::sync::Mutex::new(initial_infra)),
        infra_path,
        last_ping_ms: Arc::new(std::sync::Mutex::new(None)),
        work_dir: work_dir.clone(),
        has_watchers: Arc::new(std::sync::atomic::AtomicBool::new(initial_watchers)),
    };
    {
        let state1 = state.clone();
        tokio::spawn(async move {
            while let Some((call, reply)) = bridge_rx.recv().await {
                let state = state1.clone();
                tokio::spawn(async move {
                    let result = tg_bridge(&state, call).await;
                    let _ = reply.send(result);
                });
            }
        });
        let state2 = state.clone();
        tokio::spawn(async move {
            while let Some(actions) = actions_rx.recv().await {
                execute_actions(&state2, None, actions).await;
            }
        });

        let state3 = state.clone();
        tokio::spawn(async move {
            let actions = state3.modules.ready_all().await;
            execute_actions(&state3, None, actions).await;
        });
    }
    warm_peers(&state).await;
    resume_farms(&state).await;
    ensure_base_settings(&state);
    spawn_helper_bot(&state);
    spawn_backup_loop(&state);
    {




        let infra = infra_of(&state);
        if infra.bot_token.is_none() || infra.forum_channel_id.is_none() {
            let state2 = state.clone();
            tokio::spawn(async move {
                match run_setup(&state2).await {
                    Ok(text) => info!("onboarding: {text}"),
                    Err(e) => warn!("onboarding failed: {e}"),
                }
            });
        }
        if db_get(&state, "settings", "welcomed").and_then(|v| v.as_bool()) != Some(true) {
            db_set(&state, "settings", "welcomed", serde_json::json!(true));
            if let Some(self_id) = self_peer_id {
                let peer = resolve_peer_ref(&state, self_id, None).await;
                let _ = client.send_message(peer, input_html("⚡️ <b>ElysRust подключён.</b>\nБазовые настройки как в Elys: префикс <code>.</code>, команды только владельца, rate limit 30/мин, авто-бэкап каждые 24 ч в свой форум.\nСвоя инфраструктура (бот, форум, папка): <code>.setup</code>\nНастройки: <code>.settings</code> · Помощь: <code>.help</code>")).await;
            }
        }
    }
    info!(
        "ElysRust {VERSION} ready, modules={}, prefix={:?}, self_known={}",
        serde_json::json!(state.module_names()),
        state.cfg.prefix,
        self_peer_id.is_some()
    );








    let mut updates = client
        .stream_updates(updates, UpdatesConfiguration { catch_up: true })
        .await
        .map_err(|e| anyhow::anyhow!("stream_updates: {e}"))?;
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            update = updates.next() => {
                match update {
                    Ok(Update::NewMessage(message)) => {



                        let state = state.clone();
                        tokio::spawn(async move {


                            let is_self = Some(message.peer_id()) == self_peer_id;
                            let _is_command = (message.outgoing() || is_self)
                                && message.text().starts_with(&setting_prefix(&state));
                            if state
                                .has_watchers
                                .load(std::sync::atomic::Ordering::Relaxed)
                                && message.date().as_second() >= state.started_unix - 5
                            {
                                let ctx = build_command_context(&message, String::new()).await;
                                let actions = state.modules.watcher(ctx).await;
                                if !actions.is_empty() {
                                    execute_actions(&state, Some(&message), actions).await;
                                }
                            }
                            if message.outgoing() || is_self {
                                let snippet: String =
                                    message.text().chars().take(20).collect();
                                debug!(
                                    outgoing = message.outgoing(),
                                    is_self,
                                    id = message.id(),
                                    text = %snippet,
                                    "update: NewMessage"
                                );
                                handle_command(&state, message).await;
                            }
                        });
                    }
                    Ok(other) => {
                        debug!(variant = update_variant(&other), "update: other");
                    }
                    Err(e) => {
                        error!("updates stream error: {e}");
                        break;
                    }
                }
            }
        }
    }
    info!("shutting down");
    let _ = updates.sync_update_state().await;
    handle.quit();
    let _ = pool_task.await;
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return;
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("elys-rust {VERSION}");
        return;
    }
    let mut config_path = PathBuf::from("config.toml");
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--config" {
            if let Some(p) = args.get(i + 1) {
                config_path = PathBuf::from(p);
                i += 1;
            } else {
                eprintln!("--config requires a path");
                std::process::exit(2);
            }
        }
        i += 1;
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "elys_rust=info".into()),
        )
        .init();
    let cfg = match Config::load(&config_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("elys-rust: {e:#}");
            std::process::exit(2);
        }
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("tokio runtime");
    if let Err(e) = runtime.block_on(run(cfg, args)) {
        eprintln!("elys-rust: {e:#}");
        std::process::exit(1);
    }
}
