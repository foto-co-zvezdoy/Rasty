use anyhow::{anyhow, Result};
use std::collections::HashMap;

const FORBIDDEN: &[(&str, &str)] = &[
    ("telethon", "uses Telethon API directly"),
    ("hikkatl", "uses hikkatl (Telethon fork) API"),
    ("self.client", "calls the Telegram client API"),
    ("client.", "calls the Telegram client API"),
    ("subprocess", "runs subprocesses"),
    ("import os", "imports os"),
    ("import sys", "imports sys"),
    ("eval(", "uses eval"),
    ("exec(", "uses exec"),
    ("send_file", "sends media/files"),
    ("download", "downloads media/files"),
    ("upload", "uploads media/files"),
    ("Input", "uses raw TL Input types"),
    ("functions.", "uses raw TL functions"),
    ("types.", "uses raw TL types"),
    ("client_ready", "has a client_ready lifecycle hook"),
    ("watcher", "has a watcher (incoming-message hook)"),
    ("inline", "uses inline forms/buttons"),
];

const ALLOWED_IMPORTS: &[&str] = &[
    "from .. import loader, utils",
    "from .. import utils, loader",
    "from .. import loader",
    "from .. import utils",
    "import logging",
    "import requests",
    "import aiohttp",
];

pub struct Translated {
    pub lua: String,
    pub commands: Vec<String>,
    pub name: Option<String>,
    pub description: Option<String>,
}

fn lua_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\{}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn truncate(s: &str) -> String {
    let s = s.trim();
    if s.chars().count() > 80 {
        format!("{}...", s.chars().take(80).collect::<String>())
    } else {
        s.to_string()
    }
}

#[derive(Debug, Clone)]
enum Seg {
    Lit(String),

    Expr(String),
}

fn segs_to_lua(segs: &[Seg]) -> String {
    if segs.is_empty() {
        return "\"\"".to_string();
    }
    let mut parts: Vec<String> = Vec::new();
    for seg in segs {
        match seg {
            Seg::Lit(t) if !t.is_empty() => parts.push(format!("\"{}\"", lua_escape(t))),
            Seg::Lit(_) => {}
            Seg::Expr(e) => parts.push(format!("tostring({e})")),
        }
    }
    if parts.is_empty() {
        "\"\"".to_string()
    } else {
        parts.join(" .. ")
    }
}

#[derive(Default)]
struct Env {

    vars: HashMap<String, String>,

    arg_lists: Vec<String>,
    module_name: String,
}

impl Env {
    fn resolve_expr(&self, expr: &str) -> Result<Seg> {
        let expr = expr.trim();

        if let Some(open) = expr.find('[') {
            if expr.ends_with(']') {
                let var = expr[..open].trim();
                let idx = expr[open + 1..expr.len() - 1].trim();
                if self.arg_lists.iter().any(|v| v == var) {
                    if let Ok(n) = idx.parse::<usize>() {
                        return Ok(Seg::Expr(format!(
                            "((ctx:args():gmatch(\"%S+\")() and (function() local t={{}} for w in ctx:args():gmatch(\"%S+\") do t[#t+1]=w end return t[{}] end)()) or \"\")",
                            n + 1
                        )));
                    }
                }

                if var == "self.config" {
                    let key = parse_plain_string(idx)?;
                    return Ok(Seg::Expr(format!(
                        "(db.get(\"{}\", \"{}\") or \"\")",
                        lua_escape(&self.module_name),
                        lua_escape(&key)
                    )));
                }
            }
        }
        if expr == "args" {
            return Ok(Seg::Expr("ctx:args()".to_string()));
        }
        if let Some(lua) = self.vars.get(expr) {
            return Ok(Seg::Expr(lua.clone()));
        }

        if let Some(var) = expr.strip_suffix(".text") {
            if let Some(lua) = self.vars.get(var.trim()) {
                return Ok(Seg::Expr(lua.clone()));
            }
        }
        anyhow::bail!(
            "f-string/variable expression `{}` is not supported (only args and simple local variables)",
            truncate(expr)
        )
    }
}

fn parse_plain_string(s: &str) -> Result<String> {
    let segs = parse_py_string(s, &Env::default())?;
    let mut out = String::new();
    for seg in segs.0 {
        match seg {
            Seg::Lit(t) => out.push_str(&t),
            Seg::Expr(_) => anyhow::bail!("expected a plain string literal"),
        }
    }
    Ok(out)
}

fn parse_py_string<'a>(s: &'a str, env: &Env) -> Result<(Vec<Seg>, &'a str)> {
    let s = s.trim_start();
    let (is_f, s) = if let Some(rest) = s.strip_prefix('f').or_else(|| s.strip_prefix('F')) {

        if rest.starts_with('"') || rest.starts_with('\'') {
            (true, rest)
        } else {
            (false, s)
        }
    } else {
        (false, s)
    };
    let quote = s.chars().next().ok_or_else(|| anyhow!("expected string"))?;
    if quote != '"' && quote != '\'' {
        anyhow::bail!("expected a string literal, got: {}", truncate(s));
    }
    let triple = s.starts_with(&format!("{quote}{quote}{quote}"));
    let body_start = if triple { 3 } else { 1 };
    let body = &s[body_start..];
    let mut segs: Vec<Seg> = Vec::new();
    let mut cur = String::new();
    let mut chars = body.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if triple {
            if body[i..].starts_with(&format!("{quote}{quote}{quote}")) {
                if !cur.is_empty() {
                    segs.push(Seg::Lit(cur));
                }
                return Ok((segs, &body[i + 3..]));
            }
        } else if c == quote {
            if !cur.is_empty() || segs.is_empty() {
                segs.push(Seg::Lit(cur));
            }
            return Ok((segs, &body[i + 1..]));
        }
        match c {
            '\\' => match chars.next() {
                Some((_, 'n')) => cur.push('\n'),
                Some((_, 't')) => cur.push('\t'),
                Some((_, 'r')) => cur.push('\r'),
                Some((_, other)) => cur.push(other),
                None => anyhow::bail!("unterminated string escape"),
            },
            '{' if is_f => {
                if chars.peek().map(|(_, ch)| *ch) == Some('{') {
                    chars.next();
                    cur.push('{');
                    continue;
                }
                let mut expr = String::new();
                let mut closed = false;
                for (_, ch) in chars.by_ref() {
                    if ch == '}' {
                        closed = true;
                        break;
                    }
                    expr.push(ch);
                }
                if !closed {
                    anyhow::bail!("unterminated f-string placeholder");
                }
                if !cur.is_empty() {
                    segs.push(Seg::Lit(std::mem::take(&mut cur)));
                }
                segs.push(env.resolve_expr(&expr)?);
            }
            '}' if is_f => {
                if chars.peek().map(|(_, ch)| *ch) == Some('}') {
                    chars.next();
                    cur.push('}');
                } else {
                    anyhow::bail!("unmatched }} in f-string");
                }
            }
            c => cur.push(c),
        }
    }
    anyhow::bail!("unterminated string literal")
}

fn parse_string_expr(s: &str, env: &Env) -> Result<String> {
    let s = s.trim();

    let mut parts: Vec<String> = Vec::new();
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut cur = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                cur.push(c);
                if c == '\\' {
                    if let Some(n) = chars.next() {
                        cur.push(n);
                    }
                } else if c == q {
                    quote = None;
                }
            }
            None => match c {
                '"' | '\'' => {
                    quote = Some(c);
                    cur.push(c);
                }
                '(' | '[' => {
                    depth += 1;
                    cur.push(c);
                }
                ')' | ']' => {
                    depth -= 1;
                    cur.push(c);
                }
                '+' if depth == 0 => {
                    parts.push(std::mem::take(&mut cur));
                }
                _ => cur.push(c),
            },
        }
    }
    parts.push(cur);
    let mut lua_parts: Vec<String> = Vec::new();
    for part in &parts {
        let part = part.trim();
        if part.is_empty() {
            anyhow::bail!("empty part in string expression `{}`", truncate(s));
        }
        if part.starts_with('"')
            || part.starts_with('\'')
            || ((part.starts_with('f') || part.starts_with('F'))
                && (part[1..].starts_with('"') || part[1..].starts_with('\'')))
        {
            let (segs, tail) = parse_py_string(part, env)?;
            if !tail.trim().is_empty() {
                anyhow::bail!("unsupported trailing code after string: `{}`", truncate(tail));
            }
            lua_parts.push(segs_to_lua(&segs));
        } else if let Some(inner) = part
            .strip_prefix("str(")
            .and_then(|p| p.strip_suffix(')'))
        {
            lua_parts.push(format!("tostring({})", expr_to_lua(inner.trim(), env)?));
        } else {
            lua_parts.push(format!("tostring({})", expr_to_lua(part, env)?));
        }
    }
    Ok(lua_parts.join(" .. "))
}

fn expr_to_lua(expr: &str, env: &Env) -> Result<String> {
    let expr = expr.trim();
    match env.resolve_expr(expr)? {
        Seg::Expr(lua) => Ok(lua),
        Seg::Lit(t) => Ok(format!("\"{}\"", lua_escape(&t))),
    }
}

fn split_args(s: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut cur = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                cur.push(c);
                if c == '\\' {
                    if let Some(n) = chars.next() {
                        cur.push(n);
                    }
                } else if c == q {
                    quote = None;
                }
            }
            None => match c {
                '"' | '\'' => {
                    quote = Some(c);
                    cur.push(c);
                }
                '(' | '[' | '{' => {
                    depth += 1;
                    cur.push(c);
                }
                ')' | ']' | '}' => {
                    depth -= 1;
                    cur.push(c);
                }
                ',' if depth == 0 => parts.push(std::mem::take(&mut cur)),
                _ => cur.push(c),
            },
        }
    }
    if !cur.trim().is_empty() {
        parts.push(cur);
    }
    parts.into_iter().map(|p| p.trim().to_string()).collect()
}

fn call_args<'a>(bt: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = bt.strip_prefix(prefix)?;
    rest.strip_suffix(')')
}

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

pub fn translate_py(source: &str) -> Result<Translated> {
    for (needle, reason) in FORBIDDEN {
        if source.contains(needle) {
            anyhow::bail!("module {reason} (`{needle}`) — not supported by the simple translator");
        }
    }
    for line in source.lines() {
        let t = line.trim();
        if t.starts_with("import ") || t.starts_with("from ") {
            if !ALLOWED_IMPORTS.iter().any(|a| t == *a) {
                anyhow::bail!("unsupported import: `{}`", truncate(t));
            }
        }
        if t.starts_with("@loader.") && t != "@loader.tds" {
            anyhow::bail!("unsupported loader decorator: `{}`", truncate(t));
        }
    }

    let mut module_name: Option<String> = None;
    let mut description: Option<String> = None;
    for line in source.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("class ") {
            let name = rest
                .split(|c| c == '(' || c == ':' || c == ' ')
                .next()
                .unwrap_or("")
                .trim();
            if !name.is_empty() {
                module_name = Some(name.trim_end_matches("Mod").to_lowercase());
            }
        }
        if description.is_none() {
            if let Some(rest) = t.strip_prefix("\"name\":") {
                if let Ok(v) = parse_plain_string(rest.trim().trim_end_matches(',')) {
                    if module_name.is_none() {
                        module_name = Some(v.to_lowercase());
                    }
                    description = Some(v);
                }
            }
        }
    }
    let mod_key = module_name.clone().unwrap_or_else(|| "py_module".to_string());

    let lines: Vec<&str> = source.lines().collect();
    let mut commands: Vec<String> = Vec::new();
    let mut lua = String::from("-- translated from a simple Hikka/Heroku .py module by ElysRust\n");
    if let Some(name) = &module_name {
        lua.push_str(&format!("-- module: {name}\n"));
    }
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("async def ") {
            let name = rest.split('(').next().unwrap_or("").trim();
            if name == "__init__" || name == "client_ready" {
                anyhow::bail!("method `{name}` is a lifecycle hook — not supported");
            }
            if !name.ends_with("cmd") || name.len() <= 3 {
                anyhow::bail!(
                    "method `{name}` is not a *cmd command — helper/lifecycle methods are not supported"
                );
            }
            let cmd = name[..name.len() - 3].to_lowercase();
            let def_indent = indent_of(line);
            i += 1;
            let mut env = Env {
                module_name: mod_key.clone(),
                ..Default::default()
            };
            let mut body_lua: Vec<String> = Vec::new();
            let mut saw_action = false;
            while i < lines.len() {
                let bline = lines[i];
                let bt = bline.trim();
                if bt.is_empty() || bt.starts_with('#') {
                    i += 1;
                    continue;
                }
                if indent_of(bline) <= def_indent {
                    break;
                }
                i += 1;
                if bt == "pass" || bt == "return" {
                    continue;
                }
                if bt.starts_with("\"\"\"") || bt.starts_with("'''") {
                    let q = &bt[..3];
                    if bt.len() < 6 || !bt[3..].contains(q) {
                        while i < lines.len() {
                            let l = lines[i];
                            i += 1;
                            if l.contains(q) {
                                break;
                            }
                        }
                    }
                    continue;
                }

                if let Some(url) = parse_aiohttp_get(bt) {
                    env.vars.insert(
                        "__aiohttp_url".to_string(),
                        format!("http.get(\"{}\")", lua_escape(&url)),
                    );
                    continue;
                }
                if bt.starts_with("async with aiohttp.ClientSession") {
                    continue;
                }
                let (lua_line, is_action) = translate_statement(bt, &mut env)?;
                if let Some(l) = lua_line {
                    body_lua.push(l);
                }
                saw_action = saw_action || is_action;
            }
            if !saw_action {
                anyhow::bail!("command `{cmd}` has no supported action (edit/reply/answer/delete)");
            }
            lua.push_str(&format!(
                "command(\"{cmd}\", function(ctx)\n{}\nend)\n",
                body_lua
                    .iter()
                    .map(|a| format!("  {a}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            ));
            commands.push(cmd);
            continue;
        }
        if t.starts_with("def ") {
            let name = t[4..].split('(').next().unwrap_or("").trim();
            if name != "__init__" {
                anyhow::bail!(
                    "method `{name}` is not a *cmd command — helper methods are not supported"
                );
            }

            let def_indent = indent_of(line);
            i += 1;
            while i < lines.len() {
                let bline = lines[i];
                if !bline.trim().is_empty() && indent_of(bline) <= def_indent {
                    break;
                }
                i += 1;
            }
            continue;
        }
        i += 1;
    }
    if commands.is_empty() {
        anyhow::bail!("no *cmd command methods found — not a simple Hikka/Heroku module");
    }
    Ok(Translated {
        lua,
        commands,
        name: module_name,
        description,
    })
}

fn parse_aiohttp_get(bt: &str) -> Option<String> {
    let rest = bt.strip_prefix("async with ")?;
    let open = rest.find(".get(")?;
    let after = &rest[open + 5..];
    let (segs, tail) = parse_py_string(after, &Env::default()).ok()?;
    if !tail.trim_start().starts_with(')') {
        return None;
    }
    let mut url = String::new();
    for seg in segs {
        match seg {
            Seg::Lit(t) => url.push_str(&t),
            Seg::Expr(_) => return None,
        }
    }
    Some(url)
}

fn translate_statement(bt: &str, env: &mut Env) -> Result<(Option<String>, bool)> {
    let stmt = bt.strip_prefix("await ").unwrap_or(bt);

    if stmt == "message.delete()" {
        return Ok((Some("ctx:delete()".to_string()), true));
    }

    for (prefix, lua_fn) in [("message.edit(", "edit"), ("message.reply(", "reply")] {
        if let Some(inner) = call_args(stmt, prefix) {
            let args = split_args(inner);
            if args.len() != 1 {
                anyhow::bail!(
                    "unsupported arguments in `{}` (only a plain string expression is supported)",
                    truncate(bt)
                );
            }
            let expr = parse_string_expr(&args[0], env)?;
            return Ok((Some(format!("ctx:{lua_fn}({expr})")), true));
        }
    }

    if let Some(inner) = call_args(stmt, "utils.answer(") {
        let args = split_args(inner);
        if args.len() != 2 || args[0] != "message" {
            anyhow::bail!("unsupported utils.answer call: `{}`", truncate(bt));
        }
        let expr = parse_string_expr(&args[1], env)?;
        return Ok((Some(format!("ctx:edit({expr})")), true));
    }

    if let Some(inner) = call_args(stmt, "self.db.set(") {
        let args = split_args(inner);
        if args.len() != 3 {
            anyhow::bail!("unsupported self.db.set call: `{}`", truncate(bt));
        }
        let key = parse_plain_string(&args[1])
            .map_err(|_| anyhow!("self.db.set key must be a string literal"))?;
        let value = parse_string_expr(&args[2], env)?;
        return Ok((
            Some(format!(
                "db.set(\"{}\", \"{}\", {value})",
                lua_escape(&env.module_name),
                lua_escape(&key)
            )),
            false,
        ));
    }

    if let Some(eq) = find_assignment(bt) {
        let (lhs, rhs) = bt.split_at(eq);
        let var = lhs.trim();
        let rhs = rhs[1..].trim();
        if !var.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            || var.is_empty()
            || var.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false)
        {
            anyhow::bail!("unsupported assignment target in `{}`", truncate(bt));
        }
        return translate_assignment(var, rhs, env);
    }

    anyhow::bail!(
        "unsupported line in command body: `{}` (supported: message.edit/reply/delete, utils.answer, simple variables, args, requests/aiohttp GET, self.db)",
        truncate(bt)
    )
}

fn find_assignment(bt: &str) -> Option<usize> {
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let bytes = bt.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        let c = b as char;
        match quote {
            Some(q) => {
                if c == q && (i == 0 || bytes[i - 1] != b'\\') {
                    quote = None;
                }
            }
            None => match c {
                '"' | '\'' => quote = Some(c),
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth -= 1,
                '=' if depth == 0 => {
                    let prev_ok = i == 0 || !matches!(bytes[i - 1], b'=' | b'!' | b'<' | b'>');
                    let next_ok = bytes.get(i + 1).map(|n| *n != b'=').unwrap_or(true);
                    if prev_ok && next_ok {
                        return Some(i);
                    }
                }
                _ => {}
            },
        }
    }
    None
}

fn translate_assignment(
    var: &str,
    rhs: &str,
    env: &mut Env,
) -> Result<(Option<String>, bool)> {
    let rhs = rhs.strip_prefix("await ").unwrap_or(rhs).trim();

    if rhs.starts_with("utils.get_args_raw(") {
        env.vars.insert(var.to_string(), "ctx:args()".to_string());
        return Ok((None, false));
    }

    if rhs.starts_with("utils.get_args(") {
        env.arg_lists.push(var.to_string());
        env.vars.insert(var.to_string(), "ctx:args()".to_string());
        return Ok((None, false));
    }

    if rhs.starts_with("message.text.split(") || rhs == "message.text" {
        env.arg_lists.push(var.to_string());
        env.vars.insert(var.to_string(), "ctx:args()".to_string());
        return Ok((None, false));
    }

    for (prefix, method) in [("requests.get(", "get"), ("requests.post(", "post")] {
        if let Some(inner) = call_args(rhs, prefix) {
            let args = split_args(inner);
            if args.is_empty() {
                anyhow::bail!("requests.{method} without URL is not supported");
            }
            let url = parse_plain_string(&args[0])
                .map_err(|_| anyhow!("requests.{method} URL must be a string literal"))?;
            let lua_expr = if method == "get" {
                if args.len() > 1 {
                    anyhow::bail!("requests.get with extra arguments is not supported");
                }
                format!("(http.get(\"{}\") or \"\")", lua_escape(&url))
            } else {
                let body = if args.len() > 1 {
                    parse_string_expr(args[1].trim_start_matches("data=").trim(), env)?
                } else {
                    "\"\"".to_string()
                };
                format!("(http.post(\"{}\", {body}) or \"\")", lua_escape(&url))
            };
            env.vars.insert(var.to_string(), var.to_string());
            return Ok((Some(format!("local {var} = {lua_expr}")), false));
        }
    }

    if rhs.ends_with(".text()") {
        if let Some(url_expr) = env.vars.get("__aiohttp_url").cloned() {
            env.vars.insert(var.to_string(), var.to_string());
            return Ok((Some(format!("local {var} = ({url_expr} or \"\")")), false));
        }
        anyhow::bail!("`await ....text()` without a preceding aiohttp session.get is not supported");
    }

    if let Some(inner) = call_args(rhs, "self.db.get(") {
        let args = split_args(inner);
        if args.len() < 2 || args.len() > 3 {
            anyhow::bail!("unsupported self.db.get call");
        }
        let key = parse_plain_string(&args[1])
            .map_err(|_| anyhow!("self.db.get key must be a string literal"))?;
        let default = if args.len() == 3 {
            parse_string_expr(&args[2], env)?
        } else {
            "\"\"".to_string()
        };
        env.vars.insert(var.to_string(), var.to_string());
        return Ok((
            Some(format!(
                "local {var} = db.get(\"{}\", \"{}\") or {default}",
                lua_escape(&env.module_name),
                lua_escape(&key)
            )),
            false,
        ));
    }

    if rhs.starts_with("self.config[") {
        let lua = expr_to_lua(rhs, env)?;
        env.vars.insert(var.to_string(), var.to_string());
        return Ok((Some(format!("local {var} = {lua}")), false));
    }

    let expr = parse_string_expr(rhs, env)
        .map_err(|e| anyhow!("unsupported assignment `{var} = ...`: {e:#}"))?;
    env.vars.insert(var.to_string(), var.to_string());
    Ok((Some(format!("local {var} = {expr}")), false))
}
