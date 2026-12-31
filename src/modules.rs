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
    },
}

#[derive(Debug, Clone)]
pub struct Host {
    pub work_dir: PathBuf,
    pub db_path: PathBuf,
}

impl Default for Host {
    fn default() -> Self {
        let work_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let db_path = work_dir.join("db.json");
        Self { work_dir, db_path }
    }
}

pub struct Module {
    pub name: String,
    pub path: PathBuf,

    _lua: Lua,
    pub commands: HashMap<String, Function>,
    deadline: Arc<Mutex<Option<Instant>>>,
}

pub struct ModuleSet {
    pub modules: Vec<Module>,
    pub host: Host,
}

impl Default for ModuleSet {
    fn default() -> Self {
        Self {
            modules: Vec::new(),
            host: Host::default(),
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
            if let Err(e) = self.load_file(&path) {
                errors.push(format!("{}: {e:#}", path.display()));
            }
        }
        errors
    }

    pub fn load_file(&mut self, path: &Path) -> Result<Vec<String>> {
        let name = path
            .file_stem()
            .map(|s| s.to_string_lossy().to_lowercase())
            .ok_or_else(|| anyhow!("bad module filename"))?;
        let source = std::fs::read_to_string(path)
            .with_context(|| format!("read module {}", path.display()))?;
        let module = load_lua_module(&name, path.to_path_buf(), &source, &self.host)?;
        let cmds: Vec<String> = module.commands.keys().cloned().collect();
        self.modules.retain(|m| m.name != name);
        self.modules.push(module);
        Ok(cmds)
    }

    pub fn unload(&mut self, name: &str) -> bool {
        let before = self.modules.len();
        self.modules.retain(|m| m.name != name.to_lowercase());
        self.modules.len() != before
    }

    pub fn find_command(&self, cmd: &str) -> Option<(&Module, &Function)> {
        for m in &self.modules {
            if let Some(f) = m.commands.get(cmd) {
                return Some((m, f));
            }
        }
        None
    }

    pub fn names(&self) -> Vec<String> {
        self.modules.iter().map(|m| m.name.clone()).collect()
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
                    "module execution time limit exceeded ({}s)",
                    LUA_TIME_LIMIT.as_secs()
                )));
            }
            Ok(VmState::Continue)
        },
    );
    deadline
}

fn with_deadline<T>(
    deadline: &Arc<Mutex<Option<Instant>>>,
    f: impl FnOnce() -> T,
) -> T {
    if let Ok(mut d) = deadline.lock() {
        *d = Some(Instant::now() + LUA_TIME_LIMIT);
    }
    let out = f();
    if let Ok(mut d) = deadline.lock() {
        *d = None;
    }
    out
}

fn load_lua_module(name: &str, path: PathBuf, source: &str, host: &Host) -> Result<Module> {
    let lua = Lua::new();
    let deadline = install_limits(&lua);

    {
        let globals = lua.globals();
        for g in ["os", "io", "package", "require", "loadfile", "dofile", "debug"] {
            let _ = globals.set(g, Value::Nil);
        }
    }
    install_host_api(&lua, host, None)?;
    let collected: Rc<RefCell<Vec<(String, Function)>>> = Rc::new(RefCell::new(Vec::new()));
    {
        let collected = Rc::clone(&collected);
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
    let exec = with_deadline(&deadline, || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            lua.load(source).set_name(format!("@{name}.lua")).exec()
        }))
    });
    match exec {
        Ok(Ok(())) => {}
        Ok(Err(e)) => anyhow::bail!("lua module {name} failed to load: {e}"),
        Err(_) => anyhow::bail!("lua module {name} panicked while loading"),
    }
    let commands: HashMap<String, Function> = collected.borrow_mut().drain(..).collect();
    if commands.is_empty() {
        anyhow::bail!(
            "module {name} registered no commands (expected command(\"name\", function(ctx) ... end))"
        );
    }
    Ok(Module {
        name: name.to_string(),
        path,
        _lua: lua,
        commands,
        deadline,
    })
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
        anyhow::bail!("db value nested too deeply");
    }
    Ok(match value {
        Value::Nil => serde_json::Value::Null,
        Value::Boolean(b) => serde_json::json!(*b),
        Value::Integer(i) => serde_json::json!(*i),
        Value::Number(n) => serde_json::Number::from_f64(*n)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        Value::String(s) => serde_json::json!(s.to_str().map(|v| v.to_string()).unwrap_or_default()),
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
                    let (k, v) = pair.map_err(|e| anyhow!("db table: {e}"))?;
                    let key = match &k {
                        Value::String(s) => s.to_str().map(|v| v.to_string()).unwrap_or_default(),
                        Value::Integer(i) => i.to_string(),
                        _ => anyhow::bail!("db table keys must be strings"),
                    };
                    obj.insert(key, lua_to_json(&v, depth + 1)?);
                }
                serde_json::Value::Object(obj)
            }
        }
        other => anyhow::bail!("db value type {} is not storable", other.type_name()),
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

fn http_request(method: &str, url: &str, body: Option<&str>) -> std::result::Result<String, String> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("http: only http:// and https:// URLs are allowed".to_string());
    }
    let agent = ureq::AgentBuilder::new()
        .timeout(HTTP_TIMEOUT)
        .build();
    let req = if method == "POST" {
        agent.post(url)
    } else {
        agent.get(url)
    };
    let resp = match body {
        Some(b) => {
            let ct = if b.trim_start().starts_with('{') {
                "application/json"
            } else {
                "text/plain; charset=utf-8"
            };
            req.set("Content-Type", ct).send_string(b)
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
            "http response larger than {} bytes, refusing",
            HTTP_MAX_BYTES
        ));
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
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

type ActionSink = Rc<RefCell<Vec<Action>>>;

fn install_host_api(lua: &Lua, host: &Host, actions: Option<ActionSink>) -> Result<()> {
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
                let entry = obj
                    .entry(module)
                    .or_insert_with(|| serde_json::json!({}));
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
        let get = lua
            .create_function(|lua, url: String| {
                let mut out = MultiValue::new();
                match http_request("GET", &url, None) {
                    Ok(body) => out.push_back(Value::String(lua.create_string(&body)?)),
                    Err(e) => {
                        out.push_back(Value::Nil);
                        out.push_back(Value::String(lua.create_string(&e)?));
                    }
                }
                Ok(out)
            })
            .map_err(|e| anyhow!("http.get: {e}"))?;
        http.set("get", get).map_err(|e| anyhow!("http.get set: {e}"))?;
        let post = lua
            .create_function(|lua, (url, body): (String, Option<String>)| {
                let mut out = MultiValue::new();
                match http_request("POST", &url, Some(body.as_deref().unwrap_or(""))) {
                    Ok(resp) => out.push_back(Value::String(lua.create_string(&resp)?)),
                    Err(e) => {
                        out.push_back(Value::Nil);
                        out.push_back(Value::String(lua.create_string(&e)?));
                    }
                }
                Ok(out)
            })
            .map_err(|e| anyhow!("http.post: {e}"))?;
        http.set("post", post).map_err(|e| anyhow!("http.post set: {e}"))?;
        globals
            .set("http", http)
            .map_err(|e| anyhow!("expose http: {e}"))?;
    }

    {
        let tg = lua.create_table().map_err(|e| anyhow!("tg table: {e}"))?;
        let sink = actions.as_ref().map(std::rc::Rc::clone);
        let send_message = lua
            .create_function(move |_, (chat_id, text): (i64, String)| {
                match &sink {
                    Some(actions) => {
                        actions
                            .borrow_mut()
                            .push(Action::SendMessage { chat_id, text });
                        Ok(())
                    }
                    None => Err(mlua::Error::RuntimeError(
                        "tg.send_message is only available inside a command".into(),
                    )),
                }
            })
            .map_err(|e| anyhow!("tg.send_message: {e}"))?;
        tg.set("send_message", send_message)
            .map_err(|e| anyhow!("tg.send_message set: {e}"))?;
        let sink = actions;
        let host_clone = host.clone();
        let send_file = lua
            .create_function(
                move |_, (chat_id, path, caption): (i64, String, Option<String>)| {
                    let validated = validate_send_file(&host_clone, &path)
                        .map_err(mlua::Error::RuntimeError)?;
                    match &sink {
                        Some(actions) => {
                            actions.borrow_mut().push(Action::SendFile {
                                chat_id,
                                path: validated,
                                caption: caption.unwrap_or_default(),
                            });
                            Ok(())
                        }
                        None => Err(mlua::Error::RuntimeError(
                            "tg.send_file is only available inside a command".into(),
                        )),
                    }
                },
            )
            .map_err(|e| anyhow!("tg.send_file: {e}"))?;
        tg.set("send_file", send_file)
            .map_err(|e| anyhow!("tg.send_file set: {e}"))?;
        globals.set("tg", tg).map_err(|e| anyhow!("expose tg: {e}"))?;
    }
    Ok(())
}

pub struct CommandContext {
    pub args: String,
    pub chat_id: i64,
    pub sender_id: i64,
}

pub fn run_command(
    module: &Module,
    func: &Function,
    host: &Host,
    info: &CommandContext,
) -> Result<Vec<Action>> {
    let lua = &module._lua;
    let actions: ActionSink = Rc::new(RefCell::new(Vec::new()));
    install_host_api(lua, host, Some(Rc::clone(&actions)))?;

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
    {
        let actions = Rc::clone(&actions);
        ctx_fn!("edit", move |_, (_self, text): (Table, String)| {
            actions.borrow_mut().push(Action::Edit(text));
            Ok(())
        });
    }
    {
        let actions = Rc::clone(&actions);
        ctx_fn!("reply", move |_, (_self, text): (Table, String)| {
            actions.borrow_mut().push(Action::Reply(text));
            Ok(())
        });
    }
    {
        let actions = Rc::clone(&actions);
        ctx_fn!("delete", move |_, _self: Table| {
            actions.borrow_mut().push(Action::Delete);
            Ok(())
        });
    }
    {
        let args_owned = info.args.clone();
        ctx_fn!("args", move |_, _self: Table| Ok(args_owned.clone()));
    }
    {
        let chat_id = info.chat_id;
        ctx_fn!("chat_id", move |_, _self: Table| Ok(chat_id));
    }
    {
        let sender_id = info.sender_id;
        ctx_fn!("sender_id", move |_, _self: Table| Ok(sender_id));
    }

    let call = with_deadline(&module.deadline, || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| func.call::<()>(ctx)))
    });
    match call {
        Ok(Ok(())) => Ok(actions.borrow().clone()),
        Ok(Err(e)) => Err(anyhow!("module {} command failed: {e}", module.name)),
        Err(_) => Err(anyhow!(
            "module {} panicked while running the command",
            module.name
        )),
    }
}
