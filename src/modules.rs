












use anyhow::{anyhow, Context, Result};
use mlua::{Function, HookTriggers, Lua, MultiValue, Table, Value, VmState};
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const LUA_TIME_LIMIT: Duration = Duration::from_secs(5);
pub const LUA_MEMORY_LIMIT: usize = 32 * 1024 * 1024;
pub const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
pub const HTTP_MAX_BYTES: usize = 1024 * 1024;
pub const SEND_FILE_MAX_BYTES: u64 = 20 * 1024 * 1024;





#[derive(Debug, Clone)]
pub enum Action {
    Edit(String),
    Reply(String),
    Delete,
    SendMessage { chat_id: i64, text: String },
    SendFile {
        chat_id: i64,
        path: PathBuf,
        caption: String,
        as_photo: bool,
    },
    SleepMs(u64),
    React(String),
}



#[derive(Debug, Clone)]
pub struct TgCall {
    pub method: String,
    pub params: serde_json::Value,
}

pub type Bridge =
    Arc<dyn Fn(TgCall) -> std::result::Result<serde_json::Value, String> + Send + Sync>;

#[derive(Clone)]
pub struct Host {
    pub work_dir: PathBuf,
    pub db_path: PathBuf,
    pub bridge: Option<Bridge>,
}

impl Default for Host {
    fn default() -> Self {
        let work_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let db_path = work_dir.join("db.json");
        Self {
            work_dir,
            db_path,
            bridge: None,
        }
    }
}

pub struct PendingTimer {
    pub id: u64,
    pub func: Function,
    pub delay: Duration,
    pub interval: Option<Duration>,
}

#[derive(Default)]
pub struct ExecState {
    pub actions: Vec<Action>,
    pub timers: Vec<PendingTimer>,
    pub placeholders: Vec<(String, Function)>,
    pub cancels: Vec<u64>,
}

type ExecSink = Rc<RefCell<ExecState>>;

pub struct Module {
    pub name: String,
    pub path: PathBuf,
    _lua: Lua,
    pub commands: HashMap<String, Function>,
    pub watchers: Vec<Function>,
    pub ready: Option<Function>,
    pub placeholders: HashMap<String, Function>,
    deadline: Arc<Mutex<Option<Instant>>>,
}

struct ActiveTimer {
    module: String,
    id: u64,
    func: Function,
    next: Instant,
    interval: Option<Duration>,
}

pub struct ModuleSet {
    pub modules: Vec<Module>,
    pub host: Host,
    timers: Vec<ActiveTimer>,
}

impl Default for ModuleSet {
    fn default() -> Self {
        Self {
            modules: Vec::new(),
            host: Host::default(),
            timers: Vec::new(),
        }
    }
}

impl ModuleSet {



    pub fn load_dir(&mut self, dir: &Path) -> Vec<String> {
        let mut errors = Vec::new();
        let entries = match std::fs::read_dir(dir) {
            Ok(e) => e,
            Err(_) => return errors,
        };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().map(|x| x == "lua").unwrap_or(false))
            .collect();
        paths.sort();
        for path in paths {
            if let Err(e) = self.load_file_inner(&path, false) {
                errors.push(format!("{}: {e:#}", path.display()));
            }
        }
        errors
    }



    pub fn load_file(&mut self, path: &Path) -> Result<(Vec<String>, Vec<Action>)> {
        self.load_file_inner(path, true)
    }

    fn load_file_inner(
        &mut self,
        path: &Path,
        run_ready: bool,
    ) -> Result<(Vec<String>, Vec<Action>)> {
        let name = path
            .file_stem()
            .map(|s| s.to_string_lossy().to_lowercase())
            .ok_or_else(|| anyhow!("bad module filename"))?;
        let source = std::fs::read_to_string(path)
            .with_context(|| format!("read module {}", path.display()))?;
        let (module, load_exec) = load_lua_module(&name, path.to_path_buf(), &source, &self.host)?;
        let cmds: Vec<String> = module.commands.keys().cloned().collect();
        self.modules.retain(|m| m.name != name);
        self.timers.retain(|t| t.module != name);
        self.modules.push(module);
        let mut actions = self.merge_exec(&name, load_exec);
        if run_ready {
            actions.extend(self.run_ready_of(&name));
        }
        Ok((cmds, actions))
    }

    pub fn unload(&mut self, name: &str) -> bool {
        let name = name.to_lowercase();
        let before = self.modules.len();
        self.modules.retain(|m| m.name != name);
        self.timers.retain(|t| t.module != name);
        self.modules.len() != before
    }

    pub fn names(&self) -> Vec<String> {
        self.modules.iter().map(|m| m.name.clone()).collect()
    }

    pub fn has_watchers(&self) -> bool {
        self.modules.iter().any(|m| !m.watchers.is_empty())
    }

    fn merge_exec(&mut self, module_name: &str, exec: ExecState) -> Vec<Action> {
        for id in &exec.cancels {
            self.timers.retain(|t| t.id != *id);
        }
        for timer in exec.timers {
            self.timers.push(ActiveTimer {
                module: module_name.to_string(),
                id: timer.id,
                func: timer.func,
                next: Instant::now() + timer.delay,
                interval: timer.interval,
            });
        }
        if !exec.placeholders.is_empty() {
            if let Some(m) = self.modules.iter_mut().find(|m| m.name == module_name) {
                for (name, func) in exec.placeholders {
                    m.placeholders.insert(name, func);
                }
            }
        }
        exec.actions
    }

    fn run_ready_of(&mut self, name: &str) -> Vec<Action> {
        let Some(module) = self.modules.iter().find(|m| m.name == name) else {
            return Vec::new();
        };
        let Some(func) = module.ready.clone() else {
            return Vec::new();
        };
        let ctx = CommandContext::default();
        match run_function(module, &func, &self.host.clone(), &ctx) {
            Ok(exec) => self.merge_exec(name, exec),
            Err(e) => {
                tracing::error!(module = name, "client_ready failed: {e:#}");
                Vec::new()
            }
        }
    }


    pub fn run_all_ready(&mut self) -> Vec<Action> {
        let names = self.names();
        let mut actions = Vec::new();
        for name in names {
            actions.extend(self.run_ready_of(&name));
        }
        actions
    }


    pub fn run_command(
        &mut self,
        cmd: &str,
        ctx: &CommandContext,
    ) -> Option<(String, std::result::Result<Vec<Action>, String>)> {
        let (idx, func) = self.modules.iter().enumerate().find_map(|(i, m)| {
            m.commands.get(cmd).map(|f| (i, f.clone()))
        })?;
        let name = self.modules[idx].name.clone();
        let host = self.host.clone();
        let result = run_function(&self.modules[idx], &func, &host, ctx);
        Some((
            name.clone(),
            result
                .map(|exec| self.merge_exec(&name, exec))
                .map_err(|e| format!("{e:#}")),
        ))
    }


    pub fn run_watchers(&mut self, ctx: &CommandContext) -> Vec<Action> {
        let mut actions = Vec::new();
        let jobs: Vec<(String, Vec<Function>)> = self
            .modules
            .iter()
            .filter(|m| !m.watchers.is_empty())
            .map(|m| (m.name.clone(), m.watchers.clone()))
            .collect();
        for (name, funcs) in jobs {
            for func in funcs {
                let Some(module) = self.modules.iter().find(|m| m.name == name) else {
                    break;
                };
                let host = self.host.clone();
                match run_function(module, &func, &host, ctx) {
                    Ok(exec) => actions.extend(self.merge_exec(&name, exec)),
                    Err(e) => {
                        tracing::error!(module = %name, "watcher failed: {e:#}");
                    }
                }
            }
        }
        actions
    }


    pub fn placeholder(
        &mut self,
        name: &str,
        data: &serde_json::Value,
    ) -> Option<String> {
        let (idx, func) = self.modules.iter().enumerate().find_map(|(i, m)| {
            m.placeholders.get(name).map(|f| (i, f.clone()))
        })?;
        let module = &self.modules[idx];
        let lua = &module._lua;
        let exec: ExecSink = Rc::new(RefCell::new(ExecState::default()));
        if install_host_api(lua, &self.host.clone(), Rc::clone(&exec), &module.deadline).is_err() {
            return None;
        }
        let arg = json_to_lua(lua, data).ok()?;
        let call = with_deadline(&module.deadline, || {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                func.call::<Value>(arg)
            }))
        });
        match call {
            Ok(Ok(Value::String(s))) => {
                let out = s.to_str().map(|v| v.to_string()).unwrap_or_default();
                if out.is_empty() {
                    None
                } else {
                    Some(out)
                }
            }
            Ok(Ok(_)) => None,
            Ok(Err(e)) => {
                tracing::error!(placeholder = name, "placeholder failed: {e}");
                None
            }
            Err(_) => {
                tracing::error!(placeholder = name, "placeholder panicked");
                None
            }
        }
    }

    pub fn next_timer_in(&self) -> Option<Duration> {
        self.timers
            .iter()
            .map(|t| t.next.saturating_duration_since(Instant::now()))
            .min()
    }



    pub fn run_due_timers(&mut self) -> Vec<Action> {
        let now = Instant::now();
        let mut due: Vec<(String, Function)> = Vec::new();
        let mut i = 0;
        while i < self.timers.len() {
            if self.timers[i].next <= now {
                let t = &mut self.timers[i];
                due.push((t.module.clone(), t.func.clone()));
                match t.interval {
                    Some(interval) => {
                        t.next = now + interval;
                        i += 1;
                    }
                    None => {
                        self.timers.remove(i);
                    }
                }
            } else {
                i += 1;
            }
        }
        let mut actions = Vec::new();
        for (name, func) in due {
            let Some(module) = self.modules.iter().find(|m| m.name == name) else {
                continue;
            };
            let host = self.host.clone();
            let ctx = CommandContext::default();
            match run_function(module, &func, &host, &ctx) {
                Ok(exec) => actions.extend(self.merge_exec(&name, exec)),
                Err(e) => tracing::error!(module = %name, "timer failed: {e:#}"),
            }
        }
        actions
    }
}

fn install_limits(lua: &Lua) -> Arc<Mutex<Option<Instant>>> {
    let _ = lua.set_memory_limit(LUA_MEMORY_LIMIT);
    let deadline: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    let hook_deadline = Arc::clone(&deadline);
    lua.set_hook(
        HookTriggers::new().every_nth_instruction(10_000),
        move |_, _| {
            let expired = hook_deadline
                .lock()
                .map(|d| d.map(|t| Instant::now() >= t).unwrap_or(false))
                .unwrap_or(false);
            if expired {
                return Err(mlua::Error::RuntimeError(format!(
                    "module execution time limit exceeded ({}s of Lua code)",
                    LUA_TIME_LIMIT.as_secs()
                )));
            }
            Ok(VmState::Continue)
        },
    );
    deadline
}

fn with_deadline<T>(deadline: &Arc<Mutex<Option<Instant>>>, f: impl FnOnce() -> T) -> T {
    if let Ok(mut d) = deadline.lock() {
        *d = Some(Instant::now() + LUA_TIME_LIMIT);
    }
    let out = f();
    if let Ok(mut d) = deadline.lock() {
        *d = None;
    }
    out
}



fn pause_deadline<T>(deadline: &Arc<Mutex<Option<Instant>>>, f: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let out = f();
    if let Ok(mut d) = deadline.lock() {
        if let Some(t) = *d {
            *d = Some(t + start.elapsed());
        }
    }
    out
}

fn next_timer_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn load_lua_module(
    name: &str,
    path: PathBuf,
    source: &str,
    host: &Host,
) -> Result<(Module, ExecState)> {
    let lua = Lua::new();
    let deadline = install_limits(&lua);
    {



        let globals = lua.globals();
        let _ = globals.set("debug", Value::Nil);
    }
    let exec: ExecSink = Rc::new(RefCell::new(ExecState::default()));
    install_host_api(&lua, host, Rc::clone(&exec), &deadline)?;
    let commands: Rc<RefCell<Vec<(String, Function)>>> = Rc::new(RefCell::new(Vec::new()));
    let watchers: Rc<RefCell<Vec<Function>>> = Rc::new(RefCell::new(Vec::new()));
    let ready: Rc<RefCell<Option<Function>>> = Rc::new(RefCell::new(None));
    {
        let collected = Rc::clone(&commands);
        let register = lua
            .create_function(move |_, (cmd, func): (String, Function)| {
                collected.borrow_mut().push((cmd.to_lowercase(), func));
                Ok(())
            })
            .map_err(|e| anyhow!("create command() registrar: {e}"))?;
        lua.globals()
            .set("command", register)
            .map_err(|e| anyhow!("expose command(): {e}"))?;
    }
    {
        let collected = Rc::clone(&watchers);
        let register = lua
            .create_function(move |_, func: Function| {
                collected.borrow_mut().push(func);
                Ok(())
            })
            .map_err(|e| anyhow!("create watcher() registrar: {e}"))?;
        lua.globals()
            .set("watcher", register)
            .map_err(|e| anyhow!("expose watcher(): {e}"))?;
    }
    for global in ["on_ready", "client_ready"] {
        let slot = Rc::clone(&ready);
        let register = lua
            .create_function(move |_, func: Function| {
                *slot.borrow_mut() = Some(func);
                Ok(())
            })
            .map_err(|e| anyhow!("create {global}() registrar: {e}"))?;
        lua.globals()
            .set(global, register)
            .map_err(|e| anyhow!("expose {global}(): {e}"))?;
    }
    let exec_result = with_deadline(&deadline, || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            lua.load(source).set_name(format!("@{name}.lua")).exec()
        }))
    });
    match exec_result {
        Ok(Ok(())) => {}
        Ok(Err(e)) => anyhow::bail!("lua module {name} failed to load: {e}"),
        Err(_) => anyhow::bail!("lua module {name} panicked while loading"),
    }
    let commands: HashMap<String, Function> = commands.borrow_mut().drain(..).collect();
    let watchers = watchers.borrow_mut().drain(..).collect::<Vec<_>>();
    let ready = ready.borrow_mut().take();
    let load_exec = std::mem::take(&mut *exec.borrow_mut());
    if commands.is_empty()
        && watchers.is_empty()
        && ready.is_none()
        && load_exec.timers.is_empty()
        && load_exec.placeholders.is_empty()
    {
        anyhow::bail!(
            "module {name} registered nothing (expected command/watcher/client_ready)"
        );
    }
    Ok((
        Module {
            name: name.to_string(),
            path,
            _lua: lua,
            commands,
            watchers,
            ready,
            placeholders: HashMap::new(),
            deadline,
        },
        load_exec,
    ))
}



pub(crate) fn db_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn db_read(path: &Path) -> serde_json::Value {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .filter(|v: &serde_json::Value| v.is_object())
        .unwrap_or_else(|| serde_json::json!({}))
}

fn db_write(path: &Path, value: &serde_json::Value) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).ok();
        }
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string(value)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn lua_to_json(value: &Value, depth: usize) -> Result<serde_json::Value> {
    if depth > 16 {
        anyhow::bail!("value nested too deeply");
    }
    Ok(match value {
        Value::Nil => serde_json::Value::Null,
        Value::Boolean(b) => serde_json::json!(*b),
        Value::Integer(i) => serde_json::json!(*i),
        Value::Number(n) => serde_json::Number::from_f64(*n)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        Value::String(s) => {
            serde_json::json!(s.to_str().map(|v| v.to_string()).unwrap_or_default())
        }
        Value::Table(t) => {
            let len = t.len().unwrap_or(0);
            let mut is_array = len > 0;
            let mut arr = Vec::new();
            if is_array {
                for i in 1..=len {
                    match t.get::<Value>(i) {
                        Ok(v) if !matches!(v, Value::Nil) => {
                            arr.push(lua_to_json(&v, depth + 1)?)
                        }
                        _ => {
                            is_array = false;
                            break;
                        }
                    }
                }
            }
            if is_array {
                serde_json::Value::Array(arr)
            } else {
                let mut obj = serde_json::Map::new();
                for pair in t.clone().pairs::<Value, Value>() {
                    let (k, v) = pair.map_err(|e| anyhow!("table: {e}"))?;
                    let key = match &k {
                        Value::String(s) => {
                            s.to_str().map(|v| v.to_string()).unwrap_or_default()
                        }
                        Value::Integer(i) => i.to_string(),
                        _ => anyhow::bail!("table keys must be strings"),
                    };
                    obj.insert(key, lua_to_json(&v, depth + 1)?);
                }
                serde_json::Value::Object(obj)
            }
        }
        other => anyhow::bail!("value type {} is not convertible", other.type_name()),
    })
}

fn json_to_lua(lua: &Lua, value: &serde_json::Value) -> mlua::Result<Value> {
    Ok(match value {
        serde_json::Value::Null => Value::Nil,
        serde_json::Value::Bool(b) => Value::Boolean(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::Integer(i)
            } else {
                Value::Number(n.as_f64().unwrap_or(0.0))
            }
        }
        serde_json::Value::String(s) => Value::String(lua.create_string(s)?),
        serde_json::Value::Array(items) => {
            let t = lua.create_table()?;
            for (i, item) in items.iter().enumerate() {
                t.set(i + 1, json_to_lua(lua, item)?)?;
            }
            Value::Table(t)
        }
        serde_json::Value::Object(map) => {
            let t = lua.create_table()?;
            for (k, v) in map {
                t.set(k.as_str(), json_to_lua(lua, v)?)?;
            }
            Value::Table(t)
        }
    })
}



fn http_request(
    method: &str,
    url: &str,
    body: Option<&str>,
    headers: &[(String, String)],
) -> std::result::Result<String, String> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("http: only http:// and https:// URLs are allowed".to_string());
    }
    let agent = ureq::AgentBuilder::new().timeout(HTTP_TIMEOUT).build();
    let mut req = match method {
        "POST" => agent.post(url),
        "PUT" => agent.put(url),
        "DELETE" => agent.delete(url),
        _ => agent.get(url),
    };
    for (k, v) in headers {
        req = req.set(k, v);
    }
    let resp = match body {
        Some(b) => {
            if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type")) {
                let ct = if b.trim_start().starts_with('{') {
                    "application/json"
                } else {
                    "text/plain; charset=utf-8"
                };
                req = req.set("Content-Type", ct);
            }
            req.send_string(b)
        }
        None => req.call(),
    };
    let resp = match resp {
        Ok(r) => r,
        Err(ureq::Error::Status(_, r)) => r,
        Err(e) => return Err(format!("http {method} failed: {e}")),
    };
    let mut buf = Vec::new();
    resp.into_reader()
        .take((HTTP_MAX_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| format!("http read failed: {e}"))?;
    if buf.len() > HTTP_MAX_BYTES {
        return Err(format!(
            "http response larger than {} bytes, refusing (use tg.download_url for files)",
            HTTP_MAX_BYTES
        ));
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn headers_from_table(table: Option<Table>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(t) = table {
        for pair in t.pairs::<String, String>().flatten() {
            out.push(pair);
        }
    }
    out
}


fn download_url(host: &Host, url: &str, filename: Option<&str>) -> std::result::Result<String, String> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("tg.download_url: only http(s) URLs".to_string());
    }
    let name = filename
        .map(|f| f.rsplit('/').next().unwrap_or("file").to_string())
        .filter(|f| !f.is_empty() && f != "." && f != "..")
        .unwrap_or_else(|| {
            url.split('?')
                .next()
                .unwrap_or(url)
                .rsplit('/')
                .next()
                .filter(|f| !f.is_empty())
                .unwrap_or("file")
                .to_string()
        });
    let dir = host.work_dir.join("downloads");
    std::fs::create_dir_all(&dir).map_err(|e| format!("tg.download_url: {e}"))?;
    let resp = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(60))
        .build()
        .get(url)
        .call()
        .map_err(|e| format!("tg.download_url: {e}"))?;
    let mut buf = Vec::new();
    resp.into_reader()
        .take(SEND_FILE_MAX_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("tg.download_url read: {e}"))?;
    if buf.len() as u64 > SEND_FILE_MAX_BYTES {
        return Err(format!(
            "tg.download_url: file larger than {} MiB, refusing",
            SEND_FILE_MAX_BYTES / 1024 / 1024
        ));
    }
    let path = dir.join(&name);
    std::fs::write(&path, &buf).map_err(|e| format!("tg.download_url write: {e}"))?;
    Ok(format!("downloads/{name}"))
}



fn validate_send_file(host: &Host, raw_path: &str) -> std::result::Result<PathBuf, String> {
    let work = host
        .work_dir
        .canonicalize()
        .unwrap_or_else(|_| host.work_dir.clone());
    let candidate = if Path::new(raw_path).is_absolute() {
        PathBuf::from(raw_path)
    } else {
        work.join(raw_path)
    };
    let path = candidate
        .canonicalize()
        .map_err(|e| format!("tg.send_file: cannot open {raw_path}: {e}"))?;
    if !path.starts_with(&work) {
        return Err(
            "tg.send_file: only files inside the userbot working directory are allowed"
                .to_string(),
        );
    }
    let fname = path
        .file_name()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let ext = path
        .extension()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if fname == "config.toml"
        || fname == "db.json"
        || fname.starts_with(".env")
        || ext == "session"
        || ext == "toml"
    {
        return Err("tg.send_file: refusing to send config/session/db files".to_string());
    }
    let meta = std::fs::metadata(&path)
        .map_err(|e| format!("tg.send_file: cannot stat {raw_path}: {e}"))?;
    if !meta.is_file() {
        return Err("tg.send_file: not a regular file".to_string());
    }
    if meta.len() > SEND_FILE_MAX_BYTES {
        return Err(format!(
            "tg.send_file: file larger than {} MiB, refusing",
            SEND_FILE_MAX_BYTES / 1024 / 1024
        ));
    }
    Ok(path)
}



fn bridge_call(
    lua: &Lua,
    host: &Host,
    deadline: &Arc<Mutex<Option<Instant>>>,
    method: &str,
    params: serde_json::Value,
) -> mlua::Result<Value> {
    let Some(bridge) = &host.bridge else {
        return Err(mlua::Error::RuntimeError(format!(
            "tg.{method}: Telegram bridge is not available (module load / tests)"
        )));
    };
    let bridge = Arc::clone(bridge);
    let call = TgCall {
        method: method.to_string(),
        params,
    };
    let result = pause_deadline(deadline, move || bridge(call));
    match result {
        Ok(value) => json_to_lua(lua, &value),
        Err(e) => Err(mlua::Error::RuntimeError(format!("tg.{method}: {e}"))),
    }
}

fn value_to_json_arg(v: &Value) -> mlua::Result<serde_json::Value> {
    lua_to_json(v, 0).map_err(|e| mlua::Error::RuntimeError(format!("{e:#}")))
}



#[allow(clippy::too_many_arguments)]
fn send_media_lua(
    lua: &Lua,
    host: &Host,
    deadline: &Arc<Mutex<Option<Instant>>>,
    exec: &ExecSink,
    chat: Value,
    source: String,
    caption: Option<String>,
    reply_to: Option<i64>,
    as_photo: bool,
) -> mlua::Result<Value> {
    let chat_json = value_to_json_arg(&chat)?;
    if source.starts_with("https://") || source.starts_with("http://") {
        return bridge_call(
            lua,
            host,
            deadline,
            "send_media",
            serde_json::json!([chat_json, {"url": source}, caption.unwrap_or_default(), reply_to, as_photo]),
        );
    }
    let path = validate_send_file(host, &source).map_err(mlua::Error::RuntimeError)?;
    if host.bridge.is_some() {
        return bridge_call(
            lua,
            host,
            deadline,
            "send_media",
            serde_json::json!([chat_json, {"path": path.to_string_lossy()}, caption.unwrap_or_default(), reply_to, as_photo]),
        );
    }
    let chat_id = match &chat {
        Value::Integer(i) => *i,
        _ => {
            return Err(mlua::Error::RuntimeError(
                "tg.send_file: numeric chat_id required without bridge".into(),
            ))
        }
    };
    exec.borrow_mut().actions.push(Action::SendFile {
        chat_id,
        path,
        caption: caption.unwrap_or_default(),
        as_photo,
    });
    Ok(Value::Nil)
}






const BRIDGE_METHODS: &[&str] = &[
    "me",
    "resolve",
    "user_info",
    "chat_info",
    "dialogs",
    "history",
    "get_message",
    "get_messages",
    "search",
    "search_global",
    "participants",
    "pinned",
    "send_message",
    "edit_message",
    "delete_messages",
    "forward",
    "react",
    "pin",
    "unpin",
    "unpin_all",
    "mark_read",
    "typing",
    "inline",
    "inline_click",
    "inline_send",
    "download_media",
    "reupload_media",
    "mute",
    "unmute",
    "ban",
    "unban",
    "kick",
    "invite",
    "report_spam",
    "block",
    "unblock",
    "join_chat",
    "leave_chat",
];

fn install_host_api(
    lua: &Lua,
    host: &Host,
    exec: ExecSink,
    deadline: &Arc<Mutex<Option<Instant>>>,
) -> Result<()> {
    let globals = lua.globals();


    {
        let db = lua.create_table().map_err(|e| anyhow!("db table: {e}"))?;
        let path = host.db_path.clone();
        let get = lua
            .create_function(move |lua, (module, key): (String, String)| {
                let _guard = db_lock().lock().unwrap_or_else(|p| p.into_inner());
                let root = db_read(&path);
                let value = root
                    .get(&module)
                    .and_then(|m| m.get(&key))
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                json_to_lua(lua, &value)
            })
            .map_err(|e| anyhow!("db.get: {e}"))?;
        db.set("get", get).map_err(|e| anyhow!("db.get set: {e}"))?;
        let path = host.db_path.clone();
        let set = lua
            .create_function(move |_, (module, key, value): (String, String, Value)| {
                let json = lua_to_json(&value, 0)
                    .map_err(|e| mlua::Error::RuntimeError(format!("{e:#}")))?;
                let _guard = db_lock().lock().unwrap_or_else(|p| p.into_inner());
                let mut root = db_read(&path);
                let obj = root.as_object_mut().expect("db root is object");
                let entry = obj.entry(module).or_insert_with(|| serde_json::json!({}));
                if !entry.is_object() {
                    *entry = serde_json::json!({});
                }
                if json.is_null() {
                    entry.as_object_mut().expect("module db object").remove(&key);
                } else {
                    entry
                        .as_object_mut()
                        .expect("module db object")
                        .insert(key, json);
                }
                db_write(&path, &root)
                    .map_err(|e| mlua::Error::RuntimeError(format!("db.set: {e:#}")))?;
                Ok(())
            })
            .map_err(|e| anyhow!("db.set: {e}"))?;
        db.set("set", set).map_err(|e| anyhow!("db.set set: {e}"))?;
        globals.set("db", db).map_err(|e| anyhow!("expose db: {e}"))?;
    }



    {
        let http = lua.create_table().map_err(|e| anyhow!("http table: {e}"))?;
        for (name, method) in [("get", "GET"), ("post", "POST")] {
            let deadline = Arc::clone(deadline);
            let f = lua
                .create_function(
                    move |lua, args: MultiValue| {
                        let mut it = args.into_iter();
                        let url = match it.next() {
                            Some(Value::String(s)) => {
                                s.to_str().map(|v| v.to_string()).unwrap_or_default()
                            }
                            _ => {
                                return Err(mlua::Error::RuntimeError(
                                    "http: url string expected".into(),
                                ))
                            }
                        };
                        let (body, headers) = if method == "POST" {
                            let body = match it.next() {
                                Some(Value::String(s)) => {
                                    s.to_str().map(|v| v.to_string()).unwrap_or_default()
                                }
                                _ => String::new(),
                            };
                            let headers = match it.next() {
                                Some(Value::Table(t)) => headers_from_table(Some(t)),
                                _ => Vec::new(),
                            };
                            (Some(body), headers)
                        } else {
                            let headers = match it.next() {
                                Some(Value::Table(t)) => headers_from_table(Some(t)),
                                _ => Vec::new(),
                            };
                            (None, headers)
                        };
                        let mut out = MultiValue::new();
                        let result = pause_deadline(&deadline, || {
                            http_request(method, &url, body.as_deref(), &headers)
                        });
                        match result {
                            Ok(resp) => {
                                out.push_back(Value::String(lua.create_string(&resp)?))
                            }
                            Err(e) => {
                                out.push_back(Value::Nil);
                                out.push_back(Value::String(lua.create_string(&e)?));
                            }
                        }
                        Ok(out)
                    },
                )
                .map_err(|e| anyhow!("http.{name}: {e}"))?;
            http.set(name, f).map_err(|e| anyhow!("http.{name} set: {e}"))?;
        }
        let deadline2 = Arc::clone(deadline);
        let request = lua
            .create_function(
                move |lua,
                      (method, url, body, headers): (
                    String,
                    String,
                    Option<String>,
                    Option<Table>,
                )| {
                    let headers = headers_from_table(headers);
                    let mut out = MultiValue::new();
                    let result = pause_deadline(&deadline2, || {
                        http_request(
                            &method.to_uppercase(),
                            &url,
                            body.as_deref(),
                            &headers,
                        )
                    });
                    match result {
                        Ok(resp) => out.push_back(Value::String(lua.create_string(&resp)?)),
                        Err(e) => {
                            out.push_back(Value::Nil);
                            out.push_back(Value::String(lua.create_string(&e)?));
                        }
                    }
                    Ok(out)
                },
            )
            .map_err(|e| anyhow!("http.request: {e}"))?;
        http.set("request", request)
            .map_err(|e| anyhow!("http.request set: {e}"))?;
        globals
            .set("http", http)
            .map_err(|e| anyhow!("expose http: {e}"))?;
    }


    {
        let f = lua
            .create_function(|_, text: String| {
                tracing::info!(target: "elys_rust::lua", "module log: {text}");
                Ok(())
            })
            .map_err(|e| anyhow!("log: {e}"))?;
        globals.set("log", f).map_err(|e| anyhow!("expose log: {e}"))?;
    }


    {
        let tg = lua.create_table().map_err(|e| anyhow!("tg table: {e}"))?;

        for &method in BRIDGE_METHODS {
            let host = host.clone();
            let deadline = Arc::clone(deadline);
            let exec_fallback = Rc::clone(&exec);
            let f = lua
                .create_function(move |lua, args: MultiValue| {
                    let args: Vec<Value> = args.into_iter().collect();

                    if host.bridge.is_none() && method == "send_message" {
                        if let (Some(Value::Integer(chat_id)), Some(Value::String(text))) =
                            (args.first(), args.get(1))
                        {
                            exec_fallback.borrow_mut().actions.push(Action::SendMessage {
                                chat_id: *chat_id,
                                text: text.to_str().map(|v| v.to_string()).unwrap_or_default(),
                            });
                            return Ok(Value::Nil);
                        }
                    }
                    let mut params = Vec::new();
                    for arg in &args {
                        params.push(value_to_json_arg(arg)?);
                    }
                    bridge_call(
                        lua,
                        &host,
                        &deadline,
                        method,
                        serde_json::Value::Array(params),
                    )
                })
                .map_err(|e| anyhow!("tg.{method}: {e}"))?;
            tg.set(method, f)
                .map_err(|e| anyhow!("tg.{method} set: {e}"))?;
        }

        for (name, as_photo) in [
            ("send_file", false),
            ("send_document", false),
            ("send_photo", true),
            ("send_file_url", false),
            ("send_photo_url", true),
        ] {
            let host = host.clone();
            let deadline = Arc::clone(deadline);
            let exec = Rc::clone(&exec);
            let f = lua
                .create_function(
                    move |lua,
                          (chat, source, caption, reply_to): (
                        Value,
                        String,
                        Option<String>,
                        Option<i64>,
                    )| {
                        send_media_lua(
                            lua, &host, &deadline, &exec, chat, source, caption, reply_to,
                            as_photo,
                        )
                    },
                )
                .map_err(|e| anyhow!("tg.{name}: {e}"))?;
            tg.set(name, f).map_err(|e| anyhow!("tg.{name} set: {e}"))?;
        }

        let deadline_sleep = Arc::clone(deadline);
        let sleep = lua
            .create_function(move |_, secs: f64| {
                let capped = secs.max(0.0).min(30.0);
                pause_deadline(&deadline_sleep, || {
                    std::thread::sleep(Duration::from_secs_f64(capped));
                });
                Ok(())
            })
            .map_err(|e| anyhow!("tg.sleep: {e}"))?;
        tg.set("sleep", sleep).map_err(|e| anyhow!("tg.sleep set: {e}"))?;

        let host_dl = host.clone();
        let deadline_dl = Arc::clone(deadline);
        let download_url_fn = lua
            .create_function(move |lua, (url, filename): (String, Option<String>)| {
                let mut out = MultiValue::new();
                let result = pause_deadline(&deadline_dl, || {
                    download_url(&host_dl, &url, filename.as_deref())
                });
                match result {
                    Ok(path) => out.push_back(Value::String(lua.create_string(&path)?)),
                    Err(e) => {
                        out.push_back(Value::Nil);
                        out.push_back(Value::String(lua.create_string(&e)?));
                    }
                }
                Ok(out)
            })
            .map_err(|e| anyhow!("tg.download_url: {e}"))?;
        tg.set("download_url", download_url_fn)
            .map_err(|e| anyhow!("tg.download_url set: {e}"))?;

        let deadline_status = Arc::clone(deadline);
        let http_status = lua
            .create_function(move |_, url: String| {
                let code = pause_deadline(&deadline_status, || {
                    if !(url.starts_with("https://") || url.starts_with("http://")) {
                        return 0i64;
                    }
                    let agent = ureq::AgentBuilder::new().timeout(HTTP_TIMEOUT).build();
                    match agent.get(&url).call() {
                        Ok(r) => r.status() as i64,
                        Err(ureq::Error::Status(code, _)) => code as i64,
                        Err(_) => 0,
                    }
                });
                Ok(code)
            })
            .map_err(|e| anyhow!("tg.http_status: {e}"))?;
        tg.set("http_status", http_status)
            .map_err(|e| anyhow!("tg.http_status set: {e}"))?;




        for (name, repeat) in [("after", false), ("every", true)] {
            let exec = Rc::clone(&exec);
            let f = lua
                .create_function(move |_, (secs, func): (f64, Function)| {
                    let secs = secs.max(0.05);
                    let id = next_timer_id();
                    exec.borrow_mut().timers.push(PendingTimer {
                        id,
                        func,
                        delay: Duration::from_secs_f64(secs),
                        interval: if repeat {
                            Some(Duration::from_secs_f64(secs))
                        } else {
                            None
                        },
                    });
                    Ok(id)
                })
                .map_err(|e| anyhow!("tg.{name}: {e}"))?;
            tg.set(name, f).map_err(|e| anyhow!("tg.{name} set: {e}"))?;
        }
        {
            let exec = Rc::clone(&exec);
            let f = lua
                .create_function(move |_, id: u64| {
                    exec.borrow_mut().cancels.push(id);
                    Ok(())
                })
                .map_err(|e| anyhow!("tg.cancel_timer: {e}"))?;
            tg.set("cancel_timer", f)
                .map_err(|e| anyhow!("tg.cancel_timer set: {e}"))?;
        }
        {
            let exec = Rc::clone(&exec);
            let f = lua
                .create_function(move |_, (name, func): (String, Function)| {
                    exec.borrow_mut().placeholders.push((name, func));
                    Ok(())
                })
                .map_err(|e| anyhow!("tg.register_placeholder: {e}"))?;
            tg.set("register_placeholder", f.clone())
                .map_err(|e| anyhow!("tg.register_placeholder set: {e}"))?;
            globals
                .set("register_placeholder", f)
                .map_err(|e| anyhow!("expose register_placeholder: {e}"))?;
        }


        let reverse = lua
            .create_function(|_, text: String| Ok(text.chars().rev().collect::<String>()))
            .map_err(|e| anyhow!("tg.reverse: {e}"))?;
        tg.set("reverse", reverse)
            .map_err(|e| anyhow!("tg.reverse set: {e}"))?;
        let calc = lua
            .create_function(|lua, expr: String| {
                let mut out = MultiValue::new();
                match safe_calc(&expr) {
                    Ok(v) => out.push_back(Value::String(lua.create_string(&fmt_num(v))?)),
                    Err(e) => {
                        out.push_back(Value::Nil);
                        out.push_back(Value::String(lua.create_string(&e)?));
                    }
                }
                Ok(out)
            })
            .map_err(|e| anyhow!("tg.calc: {e}"))?;
        tg.set("calc", calc).map_err(|e| anyhow!("tg.calc set: {e}"))?;
        let calendar = lua
            .create_function(|_, (year, month): (i64, i64)| Ok(calendar_text(year, month)))
            .map_err(|e| anyhow!("tg.calendar: {e}"))?;
        tg.set("calendar", calendar)
            .map_err(|e| anyhow!("tg.calendar set: {e}"))?;
        let today = lua
            .create_function(|lua, ()| {
                let (y, m, d) = today_ymd();
                let t = lua.create_table()?;
                t.set(1, y)?;
                t.set(2, m)?;
                t.set(3, d)?;
                Ok(t)
            })
            .map_err(|e| anyhow!("tg.today: {e}"))?;
        tg.set("today", today).map_err(|e| anyhow!("tg.today set: {e}"))?;
        let choice = lua
            .create_function(|_, table: Table| {
                let len = table.len().unwrap_or(0);
                if len == 0 {
                    return Ok(Value::Nil);
                }
                let idx = 1 + (rand_u64() % len as u64) as i64;
                table.get(idx)
            })
            .map_err(|e| anyhow!("tg.choice: {e}"))?;
        tg.set("choice", choice)
            .map_err(|e| anyhow!("tg.choice set: {e}"))?;
        let randint = lua
            .create_function(|_, (a, b): (i64, i64)| {
                if b <= a {
                    return Ok(a);
                }
                Ok(a + (rand_u64() % (b - a + 1) as u64) as i64)
            })
            .map_err(|e| anyhow!("tg.randint: {e}"))?;
        tg.set("randint", randint)
            .map_err(|e| anyhow!("tg.randint set: {e}"))?;
        let url_encode = lua
            .create_function(|_, text: String| Ok(url_encode(&text)))
            .map_err(|e| anyhow!("tg.url_encode: {e}"))?;
        tg.set("url_encode", url_encode)
            .map_err(|e| anyhow!("tg.url_encode set: {e}"))?;
        let uuid = lua
            .create_function(|_, ()| Ok(uuid_v4()))
            .map_err(|e| anyhow!("tg.uuid: {e}"))?;
        tg.set("uuid", uuid).map_err(|e| anyhow!("tg.uuid set: {e}"))?;
        let now = lua
            .create_function(|_, ()| {
                Ok(std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0))
            })
            .map_err(|e| anyhow!("tg.now: {e}"))?;
        tg.set("now", now).map_err(|e| anyhow!("tg.now set: {e}"))?;
        let slice = lua
            .create_function(|_, (text, from, to): (String, i64, Option<i64>)| {
                Ok(py_slice(&text, from, to))
            })
            .map_err(|e| anyhow!("tg.slice: {e}"))?;
        tg.set("slice", slice).map_err(|e| anyhow!("tg.slice set: {e}"))?;
        let figlet = lua
            .create_function(|_, text: String| Ok(figlet_text(&text)))
            .map_err(|e| anyhow!("tg.figlet: {e}"))?;
        tg.set("figlet", figlet)
            .map_err(|e| anyhow!("tg.figlet set: {e}"))?;
        let str_format = lua
            .create_function(|_, args: MultiValue| {
                let mut it = args.into_iter();
                let template = match it.next() {
                    Some(Value::String(s)) => {
                        s.to_str().map(|v| v.to_string()).unwrap_or_default()
                    }
                    _ => return Ok(String::new()),
                };
                let mut out = template;
                for arg in it {
                    let value = match &arg {
                        Value::String(s) => {
                            s.to_str().map(|v| v.to_string()).unwrap_or_default()
                        }
                        Value::Integer(i) => i.to_string(),
                        Value::Number(n) => fmt_num(*n),
                        Value::Boolean(b) => b.to_string(),
                        _ => String::new(),
                    };
                    out = out.replacen("{}", &value, 1);
                }
                Ok(out)
            })
            .map_err(|e| anyhow!("tg.format: {e}"))?;
        tg.set("format", str_format)
            .map_err(|e| anyhow!("tg.format set: {e}"))?;
        let host_bc = host.clone();
        let barcode = lua
            .create_function(move |_, (data, filename): (String, String)| {
                barcode_png(&host_bc, &data, &filename).map_err(mlua::Error::RuntimeError)
            })
            .map_err(|e| anyhow!("tg.barcode_png: {e}"))?;
        tg.set("barcode_png", barcode)
            .map_err(|e| anyhow!("tg.barcode_png set: {e}"))?;

        globals.set("tg", tg).map_err(|e| anyhow!("expose tg: {e}"))?;
    }
    Ok(())
}



#[derive(Debug, Clone, Default)]
pub struct CommandContext {
    pub args: String,
    pub chat_id: i64,
    pub sender_id: i64,
    pub msg_id: i64,
    pub text: String,
    pub date: i64,
    pub outgoing: bool,
    pub chat_type: String,
    pub sender_name: String,
    pub reply_text: String,
    pub reply_sender_id: i64,
    pub reply_msg_id: i64,
    pub reply_has_media: bool,
    pub reply_ttl: i64,
    pub reply_file_ext: String,
}




fn run_function(
    module: &Module,
    func: &Function,
    host: &Host,
    info: &CommandContext,
) -> Result<ExecState> {
    let lua = &module._lua;
    let exec: ExecSink = Rc::new(RefCell::new(ExecState::default()));
    install_host_api(lua, host, Rc::clone(&exec), &module.deadline)?;
    let ctx = build_ctx(lua, host, &module.deadline, &exec, info)?;
    let call = with_deadline(&module.deadline, || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| func.call::<()>(ctx)))
    });
    match call {
        Ok(Ok(())) => Ok(std::mem::take(&mut *exec.borrow_mut())),
        Ok(Err(e)) => Err(anyhow!("module {} failed: {e}", module.name)),
        Err(_) => Err(anyhow!("module {} panicked while running", module.name)),
    }
}

fn build_ctx(
    lua: &Lua,
    host: &Host,
    deadline: &Arc<Mutex<Option<Instant>>>,
    exec: &ExecSink,
    info: &CommandContext,
) -> Result<Table> {
    let ctx: Table = lua.create_table().map_err(|e| anyhow!("create ctx: {e}"))?;
    macro_rules! ctx_fn {
        ($name:literal, $body:expr) => {{
            let f = lua
                .create_function($body)
                .map_err(|e| anyhow!(concat!("ctx:", $name, ": {}"), e))?;
            ctx.set($name, f)
                .map_err(|e| anyhow!(concat!("ctx.", $name, ": {}"), e))?;
        }};
    }
    let sync = host.bridge.is_some() && info.msg_id != 0;
    {
        let host = host.clone();
        let deadline = Arc::clone(deadline);
        let exec = Rc::clone(exec);
        let (chat_id, msg_id) = (info.chat_id, info.msg_id);
        ctx_fn!("edit", move |lua, (_self, text): (Table, String)| {
            if sync {
                bridge_call(
                    lua,
                    &host,
                    &deadline,
                    "edit_message",
                    serde_json::json!([chat_id, msg_id, text]),
                )?;
            } else {
                exec.borrow_mut().actions.push(Action::Edit(text));
            }
            Ok(())
        });
    }
    {
        let host = host.clone();
        let deadline = Arc::clone(deadline);
        let exec = Rc::clone(exec);
        let (chat_id, msg_id) = (info.chat_id, info.msg_id);
        ctx_fn!("reply", move |lua, (_self, text): (Table, String)| {
            if sync {
                bridge_call(
                    lua,
                    &host,
                    &deadline,
                    "send_message",
                    serde_json::json!([chat_id, text, msg_id]),
                )?;
            } else {
                exec.borrow_mut().actions.push(Action::Reply(text));
            }
            Ok(())
        });
    }
    {
        let host = host.clone();
        let deadline = Arc::clone(deadline);
        let exec = Rc::clone(exec);
        let (chat_id, msg_id) = (info.chat_id, info.msg_id);
        ctx_fn!("delete", move |lua, _self: Table| {
            if sync {
                bridge_call(
                    lua,
                    &host,
                    &deadline,
                    "delete_messages",
                    serde_json::json!([chat_id, [msg_id]]),
                )?;
            } else {
                exec.borrow_mut().actions.push(Action::Delete);
            }
            Ok(())
        });
    }
    {
        let host = host.clone();
        let deadline = Arc::clone(deadline);
        let exec = Rc::clone(exec);
        let (chat_id, msg_id) = (info.chat_id, info.msg_id);
        ctx_fn!("react", move |lua, (_self, emoji): (Table, String)| {
            if sync {
                bridge_call(
                    lua,
                    &host,
                    &deadline,
                    "react",
                    serde_json::json!([chat_id, msg_id, emoji]),
                )?;
            } else {
                exec.borrow_mut().actions.push(Action::React(emoji));
            }
            Ok(())
        });
    }
    for (name, as_photo) in [("send_file", false), ("send_photo", true)] {
        let host = host.clone();
        let deadline = Arc::clone(deadline);
        let exec = Rc::clone(exec);
        let chat_id = info.chat_id;
        let f = lua
            .create_function(
                move |lua, (_self, source, caption): (Table, String, Option<String>)| {
                    send_media_lua(
                        lua,
                        &host,
                        &deadline,
                        &exec,
                        Value::Integer(chat_id),
                        source,
                        caption,
                        None,
                        as_photo,
                    )
                },
            )
            .map_err(|e| anyhow!("ctx:{name}: {e}"))?;
        ctx.set(name, f).map_err(|e| anyhow!("ctx.{name}: {e}"))?;
    }
    {
        let host = host.clone();
        let deadline = Arc::clone(deadline);
        let (chat_id, msg_id) = (info.chat_id, info.msg_id);
        ctx_fn!("forward_to", move |lua, (_self, dest): (Table, Value)| {
            let dest = value_to_json_arg(&dest)?;
            bridge_call(
                lua,
                &host,
                &deadline,
                "forward",
                serde_json::json!([chat_id, dest, [msg_id]]),
            )
        });
    }
    {
        let host = host.clone();
        let deadline = Arc::clone(deadline);
        let (chat_id, msg_id) = (info.chat_id, info.msg_id);
        ctx_fn!("pin", move |lua, _self: Table| {
            bridge_call(
                lua,
                &host,
                &deadline,
                "pin",
                serde_json::json!([chat_id, msg_id]),
            )
        });
    }
    {
        let host = host.clone();
        let deadline = Arc::clone(deadline);
        let (chat_id, msg_id) = (info.chat_id, info.msg_id);
        ctx_fn!("download_media", move |lua, (_self, name): (Table, Option<String>)| {
            bridge_call(
                lua,
                &host,
                &deadline,
                "download_media",
                serde_json::json!([chat_id, msg_id, name]),
            )
        });
    }
    macro_rules! ctx_val {
        ($name:literal, $value:expr) => {{
            let v = ($value).clone();
            ctx_fn!($name, move |_, _self: Table| Ok(v.clone()));
        }};
    }
    ctx_val!("args", info.args);
    ctx_val!("chat_id", info.chat_id);
    ctx_val!("sender_id", info.sender_id);
    ctx_val!("msg_id", info.msg_id);
    ctx_val!("message_id", info.msg_id);
    ctx_val!("text", info.text);
    ctx_val!("date", info.date);
    ctx_val!("outgoing", info.outgoing);
    ctx_val!("chat_type", info.chat_type);
    ctx_val!("sender_name", info.sender_name);
    ctx_val!("reply_text", info.reply_text);
    ctx_val!("reply_sender_id", info.reply_sender_id);
    ctx_val!("reply_id", info.reply_msg_id);
    ctx_val!("reply_msg_id", info.reply_msg_id);
    ctx_val!("reply_has_media", info.reply_has_media);
    ctx_val!("reply_ttl", info.reply_ttl);
    ctx_val!("reply_file_ext", info.reply_file_ext);
    Ok(ctx)
}


fn rand_u64() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let n = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0x9e3779b97f4a7c15);
    let mut x = n ^ (std::process::id() as u64).wrapping_mul(0x2545f4914f6cdd1d);
    x ^= x << 13; x ^= x >> 7; x ^= x << 17;
    x
}

fn fmt_num(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 { format!("{}", v as i64) } else { format!("{v}") }
}



fn safe_calc(expr: &str) -> std::result::Result<f64, String> {
    let chars: Vec<char> = expr.chars().collect();
    fn parse_expr(c: &[char], i: &mut usize) -> std::result::Result<f64, String> {
        let mut v = parse_term(c, i)?;
        loop {
            skip_ws(c, i);
            match c.get(*i) {
                Some('+') => { *i += 1; v += parse_term(c, i)?; }
                Some('-') => { *i += 1; v -= parse_term(c, i)?; }
                _ => break,
            }
        }
        Ok(v)
    }
    fn parse_term(c: &[char], i: &mut usize) -> std::result::Result<f64, String> {
        let mut v = parse_factor(c, i)?;
        loop {
            skip_ws(c, i);
            match c.get(*i) {
                Some('*') if c.get(*i + 1) != Some(&'*') => { *i += 1; v *= parse_factor(c, i)?; }
                Some('/') => { *i += 1; let d = parse_factor(c, i)?; if d == 0.0 { return Err("division by zero".into()); } v /= d; }
                Some('%') => { *i += 1; let d = parse_factor(c, i)?; if d == 0.0 { return Err("division by zero".into()); } v %= d; }
                _ => break,
            }
        }
        Ok(v)
    }
    fn parse_factor(c: &[char], i: &mut usize) -> std::result::Result<f64, String> {
        let base = parse_unary(c, i)?;
        skip_ws(c, i);
        if c.get(*i) == Some(&'*') && c.get(*i + 1) == Some(&'*') {
            *i += 2;
            let exp = parse_factor(c, i)?;
            if exp.abs() > 1000.0 { return Err("exponent too large".into()); }
            return Ok(base.powf(exp));
        }
        Ok(base)
    }
    fn parse_unary(c: &[char], i: &mut usize) -> std::result::Result<f64, String> {
        skip_ws(c, i);
        match c.get(*i) {
            Some('-') => { *i += 1; Ok(-parse_unary(c, i)?) }
            Some('+') => { *i += 1; parse_unary(c, i) }
            Some('(') => { *i += 1; let v = parse_expr(c, i)?; skip_ws(c, i);
                if c.get(*i) != Some(&')') { return Err("expected )".into()); } *i += 1; Ok(v) }
            _ => parse_number(c, i),
        }
    }
    fn parse_number(c: &[char], i: &mut usize) -> std::result::Result<f64, String> {
        skip_ws(c, i);
        let start = *i;
        while matches!(c.get(*i), Some(ch) if ch.is_ascii_digit() || *ch == '.') { *i += 1; }
        if start == *i { return Err("expected a number".into()); }
        c[start..*i].iter().collect::<String>().parse::<f64>().map_err(|_| "bad number".to_string())
    }
    fn skip_ws(c: &[char], i: &mut usize) { while matches!(c.get(*i), Some(ch) if ch.is_whitespace()) { *i += 1; } }
    if expr.len() > 200 { return Err("expression too long".into()); }
    let mut i = 0;
    let v = parse_expr(&chars, &mut i)?;
    skip_ws(&chars, &mut i);
    if i != chars.len() { return Err("unexpected trailing characters".into()); }
    if !v.is_finite() { return Err("result is not finite".into()); }
    Ok(v)
}

fn today_ymd() -> (i64, i64, i64) {
    use std::time::{SystemTime, UNIX_EPOCH};
    let days = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| (d.as_secs() / 86400) as i64).unwrap_or(0);

    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn calendar_text(year: i64, month: i64) -> String {
    if !(1..=12).contains(&month) || !(1970..=2100).contains(&year) {
        return String::new();
    }
    let names = ["January","February","March","April","May","June","July","August","September","October","November","December"];
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let dim = [31, if leap {29} else {28}, 31,30,31,30,31,31,30,31,30,31][(month-1) as usize];

    let (mut y, mut m) = (year, month);
    if m <= 2 { y -= 1; m += 12; }
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m - 3) + 2) / 5;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    let first_wd = ((days % 7) + 7 + 4) % 7;
    let mut out = format!("{} {}\nSu Mo Tu We Th Fr Sa\n", names[(month-1) as usize], year);
    for _ in 0..first_wd { out.push_str("   "); }
    for d in 1..=dim {
        out.push_str(&format!("{d:2} "));
        if (first_wd + d) % 7 == 0 && d != dim { out.push('\n'); }
    }
    out.push('\n');
    out
}

fn url_encode(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    for chunk in bytes.chunks_mut(8) {
        let v = rand_u64().to_le_bytes();
        chunk.copy_from_slice(&v[..chunk.len()]);
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}



fn py_slice(text: &str, from: i64, to: Option<i64>) -> String {
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len() as i64;
    let norm = |i: i64| -> usize {
        if i < 0 {
            (len + i).max(0) as usize
        } else {
            i.min(len) as usize
        }
    };
    let start = norm(from);
    let end = to.map(norm).unwrap_or(chars.len());
    if end <= start {
        return String::new();
    }
    chars[start..end].iter().collect()
}



fn figlet_glyph(c: char) -> Option<[&'static str; 5]> {
    Some(match c {
        'A' => [" ### ", "#   #", "#####", "#   #", "#   #"],
        'B' => ["#### ", "#   #", "#### ", "#   #", "#### "],
        'C' => [" ####", "#    ", "#    ", "#    ", " ####"],
        'D' => ["#### ", "#   #", "#   #", "#   #", "#### "],
        'E' => ["#####", "#    ", "#### ", "#    ", "#####"],
        'F' => ["#####", "#    ", "#### ", "#    ", "#    "],
        'G' => [" ####", "#    ", "#  ##", "#   #", " ####"],
        'H' => ["#   #", "#   #", "#####", "#   #", "#   #"],
        'I' => ["#####", "  #  ", "  #  ", "  #  ", "#####"],
        'J' => ["#####", "    #", "    #", "#   #", " ### "],
        'K' => ["#   #", "#  # ", "###  ", "#  # ", "#   #"],
        'L' => ["#    ", "#    ", "#    ", "#    ", "#####"],
        'M' => ["#   #", "## ##", "# # #", "#   #", "#   #"],
        'N' => ["#   #", "##  #", "# # #", "#  ##", "#   #"],
        'O' => [" ### ", "#   #", "#   #", "#   #", " ### "],
        'P' => ["#### ", "#   #", "#### ", "#    ", "#    "],
        'Q' => [" ### ", "#   #", "#   #", "#  # ", " ## #"],
        'R' => ["#### ", "#   #", "#### ", "#  # ", "#   #"],
        'S' => [" ####", "#    ", " ### ", "    #", "#### "],
        'T' => ["#####", "  #  ", "  #  ", "  #  ", "  #  "],
        'U' => ["#   #", "#   #", "#   #", "#   #", " ### "],
        'V' => ["#   #", "#   #", "#   #", " # # ", "  #  "],
        'W' => ["#   #", "#   #", "# # #", "## ##", "#   #"],
        'X' => ["#   #", " # # ", "  #  ", " # # ", "#   #"],
        'Y' => ["#   #", " # # ", "  #  ", "  #  ", "  #  "],
        'Z' => ["#####", "   # ", "  #  ", " #   ", "#####"],
        '0' => [" ### ", "#  ##", "# # #", "##  #", " ### "],
        '1' => ["  #  ", " ##  ", "  #  ", "  #  ", "#####"],
        '2' => [" ### ", "#   #", "   # ", "  #  ", "#####"],
        '3' => ["#### ", "    #", " ### ", "    #", "#### "],
        '4' => ["   # ", "  ## ", " # # ", "#####", "   # "],
        '5' => ["#####", "#    ", "#### ", "    #", "#### "],
        '6' => [" ### ", "#    ", "#### ", "#   #", " ### "],
        '7' => ["#####", "    #", "   # ", "  #  ", "  #  "],
        '8' => [" ### ", "#   #", " ### ", "#   #", " ### "],
        '9' => [" ### ", "#   #", " ####", "    #", " ### "],
        ' ' => ["   ", "   ", "   ", "   ", "   "],
        '.' => ["   ", "   ", "   ", "   ", " # "],
        ',' => ["   ", "   ", "   ", " # ", "#  "],
        '!' => [" # ", " # ", " # ", "   ", " # "],
        '?' => [" ### ", "#   #", "   # ", "     ", "  #  "],
        '-' => ["     ", "     ", "#####", "     ", "     "],
        '+' => ["     ", "  #  ", "#####", "  #  ", "     "],
        '=' => ["     ", "#####", "     ", "#####", "     "],
        '/' => ["    #", "   # ", "  #  ", " #   ", "#    "],
        '\\' => ["#    ", " #   ", "  #  ", "   # ", "    #"],
        ':' => ["   ", " # ", "   ", " # ", "   "],
        ';' => ["   ", " # ", "   ", " # ", "#  "],
        '\'' => [" # ", " # ", "   ", "   ", "   "],
        '"' => ["# #", "# #", "   ", "   ", "   "],
        '(' => ["   #", "  # ", "  # ", "  # ", "   #"],
        ')' => ["#   ", " #  ", " #  ", " #  ", "#   "],
        '[' => ["  ##", "  # ", "  # ", "  # ", "  ##"],
        ']' => ["##  ", " #  ", " #  ", " #  ", "##  "],
        '<' => ["   #", "  # ", " #  ", "  # ", "   #"],
        '>' => ["#   ", " #  ", "  # ", " #  ", "#   "],
        '*' => ["     ", "# # #", " ### ", "# # #", "     "],
        '#' => [" # # ", "#####", " # # ", "#####", " # # "],
        '@' => [" ### ", "#   #", "# ###", "#    ", " ####"],
        '%' => ["##   #", "##  # ", "   #  ", "  # ##", " #  ##"],
        '&' => [" ### ", "#   #", " ### ", "#  # ", " ## #"],
        '_' => ["     ", "     ", "     ", "     ", "#####"],
        '|' => [" # ", " # ", " # ", " # ", " # "],
        '~' => ["     ", " ##  #", "#  ## ", "     ", "     "],
        '^' => ["  #  ", " # # ", "#   #", "     ", "     "],
        '$' => ["  #  ", " ####", " ### ", "#### ", "  #  "],
        _ => return None,
    })
}

fn figlet_translit(c: char) -> Option<&'static str> {
    Some(match c {
        'а' | 'А' => "A",
        'б' | 'Б' => "B",
        'в' | 'В' => "V",
        'г' | 'Г' => "G",
        'д' | 'Д' => "D",
        'е' | 'Е' => "E",
        'ё' | 'Ё' => "E",
        'ж' | 'Ж' => "ZH",
        'з' | 'З' => "Z",
        'и' | 'И' => "I",
        'й' | 'Й' => "Y",
        'к' | 'К' => "K",
        'л' | 'Л' => "L",
        'м' | 'М' => "M",
        'н' | 'Н' => "N",
        'о' | 'О' => "O",
        'п' | 'П' => "P",
        'р' | 'Р' => "R",
        'с' | 'С' => "S",
        'т' | 'Т' => "T",
        'у' | 'У' => "U",
        'ф' | 'Ф' => "F",
        'х' | 'Х' => "H",
        'ц' | 'Ц' => "TS",
        'ч' | 'Ч' => "CH",
        'ш' | 'Ш' => "SH",
        'щ' | 'Щ' => "SHH",
        'ъ' | 'Ъ' => "",
        'ы' | 'Ы' => "Y",
        'ь' | 'Ь' => "",
        'э' | 'Э' => "E",
        'ю' | 'Ю' => "YU",
        'я' | 'Я' => "YA",
        _ => return None,
    })
}




fn figlet_text(text: &str) -> String {
    let mut blocks: Vec<String> = Vec::new();
    for line in text.lines() {
        let mut glyphs: Vec<[&str; 5]> = Vec::new();
        for c in line.chars() {
            if let Some(t) = figlet_translit(c) {
                for tc in t.chars() {
                    if let Some(g) = figlet_glyph(tc) {
                        glyphs.push(g);
                    }
                }
            } else if let Some(g) = figlet_glyph(c.to_ascii_uppercase()) {
                glyphs.push(g);
            } else {
                glyphs.push(figlet_glyph(' ').unwrap());
            }
        }
        if glyphs.is_empty() {
            continue;
        }
        let mut rows: Vec<String> = Vec::new();
        for r in 0..5 {
            let row = glyphs
                .iter()
                .map(|g| g[r])
                .collect::<Vec<_>>()
                .join(" ");
            rows.push(row.trim_end().to_string());
        }
        blocks.push(rows.join("\n"));
    }
    blocks.join("\n")
}




const CODE128_PATTERNS: &[&str] = &[
    "212222", "222122", "222221", "121223", "121322", "131222", "122213", "122312",
    "132212", "221213", "221312", "231212", "112232", "122132", "122231", "113222",
    "123122", "123221", "223211", "221132", "221231", "213212", "223112", "312131",
    "311222", "321122", "321221", "312212", "322112", "322211", "212123", "212321",
    "232121", "111323", "131123", "131321", "112313", "132113", "132311", "211313",
    "231113", "231311", "112133", "112331", "132131", "113123", "113321", "133121",
    "313121", "211331", "231131", "213113", "213311", "213131", "311123", "311321",
    "331121", "312113", "312311", "332111", "314111", "221411", "431111", "111224",
    "111422", "121124", "121421", "141122", "141221", "112214", "112412", "122114",
    "122411", "142112", "142211", "241211", "221114", "413111", "241112", "134111",
    "111242", "121142", "121241", "114212", "124112", "124211", "411212", "421112",
    "421211", "212141", "214121", "412121", "111143", "111341", "131141", "114113",
    "114311", "411113", "411311", "113141", "114131", "311141", "411131", "211412",
    "211214", "211232", "2331112",
];

fn code128_modules(data: &str) -> std::result::Result<Vec<bool>, String> {
    let mut values: Vec<usize> = vec![104];
    for c in data.chars() {
        let code = c as u32;
        if !(32..=127).contains(&code) {
            return Err(format!(
                "tg.barcode_png: character {c:?} is not in Code128-B (ASCII 32..127)"
            ));
        }
        values.push((code - 32) as usize);
    }
    let checksum = values
        .iter()
        .enumerate()
        .map(|(i, v)| if i == 0 { *v } else { v * i })
        .sum::<usize>()
        % 103;
    values.push(checksum);
    values.push(106);
    let mut modules = Vec::new();
    for v in values {
        let pattern = CODE128_PATTERNS[v];
        for (i, w) in pattern.chars().enumerate() {
            let width = w.to_digit(10).unwrap_or(1) as usize;
            for _ in 0..width {
                modules.push(i % 2 == 0);
            }
        }
    }
    Ok(modules)
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc_data = Vec::with_capacity(4 + data.len());
    crc_data.extend_from_slice(kind);
    crc_data.extend_from_slice(data);
    out.extend_from_slice(&crc32(&crc_data).to_be_bytes());
}


fn png_grayscale(width: u32, height: u32, rows: &[Vec<u8>]) -> Vec<u8> {
    let mut raw = Vec::new();
    for row in rows {
        raw.push(0u8);
        raw.extend_from_slice(row);
    }
    let mut zlib = vec![0x78, 0x01];
    let mut chunks = raw.chunks(65535).peekable();
    while let Some(chunk) = chunks.next() {
        zlib.push(if chunks.peek().is_none() { 1 } else { 0 });
        let len = chunk.len() as u16;
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(chunk);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in &raw {
        a = (a + byte as u32) % 65521;
        b = (b + a) % 65521;
    }
    zlib.extend_from_slice(&((b << 16) | a).to_be_bytes());

    let mut png = vec![137, 80, 78, 71, 13, 10, 26, 10];
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 0, 0, 0, 0]);
    png_chunk(&mut png, b"IHDR", &ihdr);
    png_chunk(&mut png, b"IDAT", &zlib);
    png_chunk(&mut png, b"IEND", &[]);
    png
}



fn barcode_png(host: &Host, data: &str, filename: &str) -> std::result::Result<String, String> {
    let modules = code128_modules(if data.is_empty() { " " } else { data })?;
    let scale = 3usize;
    let quiet = 10 * scale;
    let width = modules.len() * scale + quiet * 2;
    let height = 120usize;
    let mut row = vec![255u8; width];
    for (i, &bar) in modules.iter().enumerate() {
        if bar {
            for x in 0..scale {
                row[quiet + i * scale + x] = 0;
            }
        }
    }
    let rows = vec![row; height];
    let png = png_grayscale(width as u32, height as u32, &rows);
    let name = filename.rsplit('/').next().unwrap_or("barcode.png");
    let name = if name.ends_with(".png") {
        name.to_string()
    } else {
        format!("{name}.png")
    };
    std::fs::write(host.work_dir.join(&name), &png)
        .map_err(|e| format!("tg.barcode_png write: {e}"))?;
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code128_patterns_valid() {
        assert_eq!(CODE128_PATTERNS.len(), 107);
        for (i, p) in CODE128_PATTERNS.iter().enumerate() {
            let sum: u32 = p.chars().map(|c| c.to_digit(10).unwrap()).sum();
            assert_eq!(sum, if i == 106 { 13 } else { 11 }, "pattern {i}");
        }
        let modules = code128_modules("Hello").unwrap();
        assert_eq!(modules.len(), 11 * 7 + 13);
    }

    #[test]
    fn barcode_png_header() {
        let dir = std::env::temp_dir().join("elys-barcode-test");
        std::fs::create_dir_all(&dir).unwrap();
        let host = Host {
            work_dir: dir.clone(),
            db_path: dir.join("db.json"),
            bridge: None,
        };
        let name = barcode_png(&host, "12345", "test-barcode").unwrap();
        let data = std::fs::read(dir.join(&name)).unwrap();
        assert_eq!(&data[..8], &[137, 80, 78, 71, 13, 10, 26, 10]);
    }

    #[test]
    fn figlet_and_slice() {
        let out = figlet_text("Hi");
        assert_eq!(out.lines().count(), 5);
        assert!(out.contains('#'));
        assert_eq!(py_slice(".figlet Hello", 8, None), "Hello");
        assert_eq!(py_slice("abcdef", -2, None), "ef");
        assert_eq!(url_encode("a b&c"), "a%20b%26c");
    }

    #[test]
    fn watcher_only_module_loads() {
        let dir = std::env::temp_dir().join("elys-watcher-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("watchonly.lua");
        std::fs::write(
            &path,
            "watcher(function(ctx) if ctx:text() == 'x' then ctx:react('🔥') end end)",
        )
        .unwrap();
        let mut set = ModuleSet::default();
        let (cmds, _) = set.load_file(&path).unwrap();
        assert!(cmds.is_empty());
        assert!(set.has_watchers());
    }
}
