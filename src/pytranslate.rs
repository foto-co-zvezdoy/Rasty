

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
    "import random",
    "import asyncio",
    "import calendar",
    "import json",
    "import math",
    "import datetime",
    "from asyncio import sleep",
    "from datetime import date",
    "from datetime import datetime",
    "from random import choice",
    "from random import randint",
];

fn import_allowed(t: &str) -> bool {
    if ALLOWED_IMPORTS.iter().any(|a| t == *a) {
        return true;
    }

    t.starts_with("from telethon.errors import")
        || t.starts_with("from telethon.tl.types import")
        || t.starts_with("from hikkatl.errors import")
        || t.starts_with("from hikkatl.tl.types import")
        || t.starts_with("from .. import")
}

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
    
    reply_vars: Vec<String>,
    declared: Vec<String>,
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
        
        if let Some((var, _field)) = expr.split_once('.') {
            if self.reply_vars.iter().any(|v| v == var.trim()) {
                return Ok(Seg::Expr("ctx:reply_text()".to_string()));
            }
        }
        
        if let Some(base) = expr.strip_suffix("[::-1]") {
            let inner = expr_to_lua(base.trim(), self)?;
            return Ok(Seg::Expr(format!("tg.reverse(tostring({inner}))")));
        }
        
        for (suffix, lua_fn) in [(".upper()", "string.upper"), (".lower()", "string.lower")] {
            if let Some(base) = expr.strip_suffix(suffix) {
                let inner = expr_to_lua(base.trim(), self)?;
                return Ok(Seg::Expr(format!("{lua_fn}(tostring({inner}))")));
            }
        }
        if let Some(base) = expr.strip_suffix(".strip()") {
            let inner = expr_to_lua(base.trim(), self)?;
            return Ok(Seg::Expr(format!(
                "(tostring({inner}):match(\"^%s*(.-)%s*$\") or \"\")"
            )));
        }
        
        if let Some(inner) = expr.strip_prefix("int(").and_then(|p| p.strip_suffix(')')) {
            let lua = expr_to_lua(inner.trim(), self)?;
            return Ok(Seg::Expr(format!("(tonumber({lua}) or 0)")));
        }
        
        if let Some(inner) = expr.strip_prefix("len(").and_then(|p| p.strip_suffix(')')) {
            let lua = expr_to_lua(inner.trim(), self)?;
            return Ok(Seg::Expr(format!("utf8.len(tostring({lua}))")));
        }
        
        for prefix in ["random.choice(", "choice("] {
            if let Some(inner) = expr.strip_prefix(prefix).and_then(|p| p.strip_suffix(')')) {
                let items = split_args(inner.trim().trim_start_matches('[').trim_end_matches(']'));
                let lua_items: Vec<String> = items
                    .iter()
                    .map(|it| parse_string_expr(it, self))
                    .collect::<Result<Vec<_>>>()?;
                return Ok(Seg::Expr(format!("tg.choice({{{}}})", lua_items.join(", "))));
            }
        }
        
        if let Some(inner) = expr.strip_prefix("random.randint(").and_then(|p| p.strip_suffix(')')) {
            let args = split_args(inner);
            if args.len() == 2 {
                return Ok(Seg::Expr(format!(
                    "tg.randint({}, {})",
                    args[0].trim(),
                    args[1].trim()
                )));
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
                Some((_, 'u')) => {
                    let hex: String = chars.by_ref().take(4).map(|(_, c)| c).collect();
                    if let Some(ch) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                        cur.push(ch);
                    }
                }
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
            if tail.trim() == "[::-1]" {
                lua_parts.push(format!("tg.reverse({})", segs_to_lua(&segs)));
            } else if !tail.trim().is_empty() {
                anyhow::bail!("unsupported trailing code after string: `{}`", truncate(tail));
            } else {
                lua_parts.push(segs_to_lua(&segs));
            }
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
    let source_owned;
    let source = if source.contains("eval(") {

        let mut ok = true;
        for part in source.split("eval(").skip(1) {
            let inner: String = part.chars().take_while(|c| *c != ')').collect();
            if !inner.trim().chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                ok = false;
            }
        }
        if ok {
            source_owned = source.replace("eval(", "__elys_calc__(");
            &source_owned
        } else {
            source
        }
    } else {
        source
    };
    let scrubbed: String = source
        .lines()
        .filter(|l| {
            let t = l.trim();
            !(t.starts_with("from telethon.errors import")
                || t.starts_with("from telethon.tl.types import")
                || t.starts_with("from hikkatl.errors import")
                || t.starts_with("from hikkatl.tl.types import"))
        })
        .collect::<Vec<_>>()
        .join("\n");
    for (needle, reason) in FORBIDDEN {
        if scrubbed.contains(needle) {
            anyhow::bail!("module {reason} (`{needle}`) — not supported by the simple translator");
        }
    }
    for line in source.lines() {
        let t = line.trim();
        if t.starts_with("import ") || t.starts_with("from ") {
            if !import_allowed(t) {
                anyhow::bail!("unsupported import: `{}`", truncate(t));
            }
        }
        if t.starts_with("@loader.")
            && !matches!(t, "@loader.tds" | "@loader.owner" | "@loader.unrestricted")
            && !t.starts_with("@loader.command")
        {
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
            let mut body_lines: Vec<(usize, String)> = Vec::new();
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
                body_lines.push((indent_of(bline), bt.to_string()));
                i += 1;
            }
            let mut declared: Vec<String> = Vec::new();
            for (_, bt) in &body_lines {
                if let Some(eq) = find_assignment(bt) {
                    let lhs = bt[..eq].trim();
                    if lhs.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                        && !lhs.is_empty()
                        && !declared.iter().any(|d| d == lhs)
                    {
                        declared.push(lhs.to_string());
                    }
                }
            }
            env.declared = declared.clone();
            let mut pos = 0usize;
            let min_indent = body_lines.first().map(|(ind, _)| *ind).unwrap_or(def_indent + 1);
            let (mut body_lua, saw_action) =
                translate_block(&body_lines, &mut pos, min_indent, &mut env)?;
            if !declared.is_empty() {
                body_lua.insert(0, format!("local {}", declared.join(", ")));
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
            if name != "__init__" && name != "register" {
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
    let bt_owned;
    let bt = if bt.contains("event.") {
        bt_owned = bt.replace("event.", "message.");
        &bt_owned
    } else {
        bt
    };
    
    if let Some(rest) = bt.strip_prefix("return ") {
        let (line, action) = translate_statement(rest.trim(), env)?;
        let line = line.map(|l| format!("{l} return"));
        return Ok((line, action));
    }
    if bt == "return" {
        return Ok((Some("return".to_string()), false));
    }
    let stmt = bt.strip_prefix("await ").unwrap_or(bt);
    
    for prefix in ["sleep(", "asyncio.sleep("] {
        if let Some(inner) = call_args(stmt, prefix) {
            let secs: f64 = inner.trim().parse().map_err(|_| {
                anyhow!("sleep argument must be a number literal: `{}`", truncate(bt))
            })?;
            if secs > 30.0 {
                anyhow::bail!("sleep longer than 30s is not supported in a command");
            }
            return Ok((Some(format!("tg.sleep({secs})")), false));
        }
    }
    
    if let Some((lhs, rhs)) = bt.split_once("+=") {
        let var = lhs.trim();
        if env.vars.contains_key(var) {
            let expr = parse_string_expr(rhs.trim(), env)?;
            return Ok((Some(format!("{var} = {var} .. {expr}")), false));
        }
    }

    if stmt == "message.delete()" {
        return Ok((Some("ctx:delete()".to_string()), true));
    }
    
    for (prefix, lua_fn) in [
        ("message.edit(", "edit"),
        ("message.reply(", "reply"),
        ("message.respond(", "reply"),
    ] {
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
        if args.len() < 2 || args[0] != "message" {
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

    if bt.contains("date.today()") {
        if let Some(eq) = find_assignment(bt) {
            let vars: Vec<&str> = bt[..eq].split(',').map(|v| v.trim()).collect();
            if vars.len() == 3 {
                for v in &vars {
                    env.vars.insert(v.to_string(), v.to_string());
                }
                return Ok((
                    Some(format!(
                        "local {}, {}, {} = table.unpack(tg.today())",
                        vars[0], vars[1], vars[2]
                    )),
                    false,
                ));
            }
        }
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
        env.vars.insert(var.to_string(), var.to_string());
        return Ok((Some(format!("{var} = ctx:args()")), false));
    }
    
    if rhs.starts_with("utils.get_args(") {
        env.arg_lists.push(var.to_string());
        env.vars.insert(var.to_string(), var.to_string());
        return Ok((Some(format!("{var} = ctx:args()")), false));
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
            return Ok((Some(format!("{var} = {lua_expr}")), false));
        }
    }
    
    if rhs.ends_with(".text()") {
        if let Some(url_expr) = env.vars.get("__aiohttp_url").cloned() {
            env.vars.insert(var.to_string(), var.to_string());
            return Ok((Some(format!("{var} = ({url_expr} or \"\")")), false));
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
                "{var} = db.get(\"{}\", \"{}\") or {default}",
                lua_escape(&env.module_name),
                lua_escape(&key)
            )),
            false,
        ));
    }
    
    if rhs.starts_with("self.config[") {
        let lua = expr_to_lua(rhs, env)?;
        env.vars.insert(var.to_string(), var.to_string());
        return Ok((Some(format!("{var} = {lua}")), false));
    }
    
    if rhs.starts_with("message.get_reply_message(") {
        env.reply_vars.push(var.to_string());
        env.vars.insert(var.to_string(), "ctx:reply_text()".to_string());
        return Ok((None, false));
    }
    
    if let Some(inner) = call_args(rhs, "__elys_calc__(") {
        let lua = expr_to_lua(inner.trim(), env)?;
        env.vars.insert(var.to_string(), var.to_string());
        return Ok((
            Some(format!(
                "{var} = tg.calc(tostring({lua})) or \"ошибка выражения\""
            )),
            false,
        ));
    }
    
    if let Some(inner) = call_args(rhs, "calendar.month(") {
        let args = split_args(inner);
        if args.len() == 2 {
            env.vars.insert(var.to_string(), var.to_string());
            return Ok((
                Some(format!(
                    "{var} = tg.calendar(tonumber({}) or 0, tonumber({}) or 0)",
                    expr_to_lua(&args[0], env)?,
                    expr_to_lua(&args[1], env)?
                )),
                false,
            ));
        }
    }
    
    if let Some((then_part, rest)) = rhs.split_once(" if ") {
        if let Some((cond, else_part)) = rest.split_once(" else ") {
            let cond_lua = translate_condition(cond.trim(), env)?;
            let then_lua = expr_to_lua(then_part.trim(), env)
                .or_else(|_| parse_string_expr(then_part.trim(), env))?;
            let else_lua = expr_to_lua(else_part.trim(), env)
                .or_else(|_| parse_string_expr(else_part.trim(), env))?;
            env.vars.insert(var.to_string(), var.to_string());
            return Ok((
                Some(format!(
                    "{var} = ({cond_lua}) and ({then_lua}) or ({else_lua})"
                )),
                false,
            ));
        }
    }
    
    if let Some(inner) = call_args(rhs, "int(") {
        let lua = expr_to_lua(inner.trim(), env)?;
        env.vars.insert(var.to_string(), var.to_string());
        return Ok((Some(format!("{var} = tonumber({lua}) or 0")), false));
    }
    
    let expr = parse_string_expr(rhs, env)
        .map_err(|e| anyhow!("unsupported assignment `{var} = ...`: {e:#}"))?;
    env.vars.insert(var.to_string(), var.to_string());
    Ok((Some(format!("{var} = {expr}")), false))
}

fn translate_condition(cond: &str, env: &Env) -> Result<String> {
    let cond = cond.trim();
    if let Some(rest) = cond.strip_prefix("not ") {
        return Ok(format!("not ({})", translate_condition(rest, env)?));
    }
    for (op, lua_op) in [(" and ", " and "), (" or ", " or ")] {
        if let Some((a, b)) = cond.split_once(op) {
            return Ok(format!(
                "({}){lua_op}({})",
                translate_condition(a, env)?,
                translate_condition(b, env)?
            ));
        }
    }
    
    for (needle, neg) in [(" not in ", true), (" in ", false)] {
        if let Some((var, list)) = cond.split_once(needle) {
            let items = split_args(list.trim().trim_start_matches('[').trim_end_matches(']'));
            let var_lua = expr_to_lua(var.trim(), env)?;
            let parts: Vec<String> = items
                .iter()
                .map(|it| parse_string_expr(it, env).map(|e| format!("tostring({var_lua}) == {e}")))
                .collect::<Result<Vec<_>>>()?;
            let joined = parts.join(" or ");
            return Ok(if neg { format!("not ({joined})") } else { format!("({joined})") });
        }
    }
    
    for op in ["==", "!=", ">=", "<=", ">", "<"] {
        if let Some((a, b)) = cond.split_once(op) {
            let lua_op = if op == "!=" { "~=" } else { op };
            let a_lua = expr_to_lua(a.trim(), env)
                .or_else(|_| parse_string_expr(a.trim(), env))?;
            let b_lua = expr_to_lua(b.trim(), env)
                .or_else(|_| parse_string_expr(b.trim(), env))?;
            return Ok(format!("({a_lua}) {lua_op} ({b_lua})"));
        }
    }
    
    if let Some(base) = cond.strip_suffix(".isdigit()") {
        let lua = expr_to_lua(base.trim(), env)?;
        return Ok(format!("(tostring({lua}):match(\"^%d+$\") ~= nil)"));
    }
    
    if env.reply_vars.iter().any(|v| v == cond) {
        return Ok("(ctx:reply_text() ~= \"\")".to_string());
    }
    if let Ok(lua) = expr_to_lua(cond, env) {
        return Ok(format!("(tostring({lua}) ~= \"\" and tostring({lua}) ~= \"nil\")"));
    }
    anyhow::bail!("unsupported condition: `{}`", truncate(cond))
}

fn translate_block(
    lines: &[(usize, String)],
    pos: &mut usize,
    min_indent: usize,
    env: &mut Env,
) -> Result<(Vec<String>, bool)> {
    let mut out: Vec<String> = Vec::new();
    let mut saw_action = false;
    while *pos < lines.len() {
        let (indent, bt) = &lines[*pos];
        if *indent < min_indent {
            break;
        }
        let bt = bt.clone();
        let indent = *indent;
        *pos += 1;
        if bt == "pass" {
            continue;
        }
        if bt.starts_with("\u{22}\u{22}\u{22}") || bt.starts_with("\u{27}\u{27}\u{27}") {
            let q = &bt[..3];
            if bt.len() < 6 || !bt[3..].contains(q) {
                while *pos < lines.len() {
                    let l = lines[*pos].1.clone();
                    *pos += 1;
                    if l.contains(q) {
                        break;
                    }
                }
            }
            continue;
        }
        if let Some(url) = parse_aiohttp_get(&bt) {
            env.vars.insert(
                "__aiohttp_url".to_string(),
                format!("http.get(\"{}\")", lua_escape(&url)),
            );
            
            let (inner, act) = translate_block(lines, pos, indent + 1, env)?;
            out.extend(inner);
            saw_action = saw_action || act;
            continue;
        }
        if bt.starts_with("async with aiohttp.ClientSession") {
            let (inner, act) = translate_block(lines, pos, indent + 1, env)?;
            out.extend(inner);
            saw_action = saw_action || act;
            continue;
        }
        
        if let Some(cond) = bt
            .strip_prefix("if ")
            .and_then(|c| c.strip_suffix(':'))
        {
            let cond_lua = translate_condition(cond, env)?;
            let (inner, act) = translate_block(lines, pos, indent + 1, env)?;
            saw_action = saw_action || act;
            out.push(format!("if {cond_lua} then"));
            out.extend(inner.into_iter().map(|l| format!("  {l}")));
            
            loop {
                if *pos >= lines.len() || lines[*pos].0 != indent {
                    break;
                }
                let next = lines[*pos].1.clone();
                if let Some(cond2) = next.strip_prefix("elif ").and_then(|c| c.strip_suffix(':')) {
                    *pos += 1;
                    let cond_lua = translate_condition(cond2, env)?;
                    let (inner, act) = translate_block(lines, pos, indent + 1, env)?;
                    saw_action = saw_action || act;
                    out.push(format!("elseif {cond_lua} then"));
                    out.extend(inner.into_iter().map(|l| format!("  {l}")));
                } else if next == "else:" {
                    *pos += 1;
                    let (inner, act) = translate_block(lines, pos, indent + 1, env)?;
                    saw_action = saw_action || act;
                    out.push("else".to_string());
                    out.extend(inner.into_iter().map(|l| format!("  {l}")));
                    break;
                } else {
                    break;
                }
            }
            out.push("end".to_string());
            continue;
        }
        
        if let Some(rest) = bt.strip_prefix("for ").and_then(|c| c.strip_suffix(':')) {
            let (var, iter) = rest
                .split_once(" in ")
                .ok_or_else(|| anyhow!("unsupported for loop: `{}`", truncate(&bt)))?;
            let var = var.trim();
            let iter = iter.trim();
            let header = if let Some(inner) = call_args(iter, "range(") {
                let args = split_args(inner);
                let (from, to) = if args.len() == 1 {
                    ("1".to_string(), format!("({})", args[0].trim()))
                } else if args.len() == 2 {
                    (format!("({} + 1)", args[0].trim()), format!("({})", args[1].trim()))
                } else {
                    anyhow::bail!("range with step is not supported");
                };
                
                format!("for {var} = {from}, math.min({to}, {from} + 99) do")
            } else if iter.starts_with('[') {
                let items = split_args(iter.trim_start_matches('[').trim_end_matches(']'));
                let lua_items: Vec<String> = items
                    .iter()
                    .map(|it| parse_string_expr(it, env))
                    .collect::<Result<Vec<_>>>()?;
                format!("for _, {var} in ipairs({{{}}}) do", lua_items.join(", "))
            } else if env.vars.contains_key(iter) {
                format!("for {var} in tostring({iter}):gmatch(utf8.charpattern) do")
            } else {
                anyhow::bail!("unsupported for iterable: `{}`", truncate(iter));
            };
            env.vars.insert(var.to_string(), var.to_string());
            let (inner, act) = translate_block(lines, pos, indent + 1, env)?;
            saw_action = saw_action || act;
            out.push(header);
            out.extend(inner.into_iter().map(|l| format!("  {l}")));
            out.push("end".to_string());
            continue;
        }

        if bt == "try:" {
            let (inner, act) = translate_block(lines, pos, indent + 1, env)?;
            saw_action = saw_action || act;
            let mut except_lines: Vec<String> = Vec::new();
            if *pos < lines.len()
                && lines[*pos].0 == indent
                && (lines[*pos].1.starts_with("except") || lines[*pos].1.starts_with("finally"))
            {
                if let Some((_, var)) = lines[*pos].1.split_once(" as ") {
                    let var = var.trim().trim_end_matches(':').trim();
                    env.vars.insert(var.to_string(), "__err".to_string());
                }
                *pos += 1;
                let (ex, act2) = translate_block(lines, pos, indent + 1, env)?;
                saw_action = saw_action || act2;
                except_lines = ex;
            }
            if except_lines.is_empty() {
                out.extend(inner);
            } else {
                out.push("local __ok, __err = pcall(function()".to_string());
                out.extend(inner.into_iter().map(|l| format!("  {l}")));
                out.push("end)".to_string());
                out.push("if not __ok then".to_string());
                out.extend(except_lines.into_iter().map(|l| format!("  {l}")));
                out.push("end".to_string());
            }
            continue;
        }
        let (lua_line, is_action) = translate_statement(&bt, env)?;
        if let Some(l) = lua_line {
            out.push(l);
        }
        saw_action = saw_action || is_action;
    }
    Ok((out, saw_action))
}
