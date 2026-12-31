












use anyhow::{anyhow, Result};
use std::collections::HashMap;

const FORBIDDEN: &[(&str, &str)] = &[
    ("subprocess", "runs subprocesses (only os.popen curl is mapped to http)"),
    ("os.system(", "runs shell commands via os.system"),
    ("__import__", "uses dynamic __import__"),
    ("compile(", "uses compile()"),
    ("self.inline.form", "uses Hikka inline forms (helper-bot forms are not mapped)"),
    ("self.inline.gallery", "uses Hikka inline gallery forms"),
    ("inline_handler", "uses Hikka inline handlers"),
    ("callback_handler", "uses Hikka callback handlers"),
];

const ALLOWED_IMPORTS: &[&str] = &[
    "import logging",
    "import requests",
    "import aiohttp",
    "import random",
    "import asyncio",
    "import calendar",
    "import json",
    "import math",
    "import datetime",
    "import os",
    "import io",
    "import uuid",
    "import re",
    "import time",
    "import pyfiglet",
    "import barcode",
    "from asyncio import sleep",
    "from datetime import date",
    "from datetime import datetime",
    "from random import choice",
    "from random import randint",
    "from requests import get",
    "from requests import post",
    "from barcode.writer import ImageWriter",
    "from telethon import functions",
    "from telethon import types",
    "from telethon import errors",
    "from hikkatl import functions",
    "from hikkatl import types",
    "from hikkatl import errors",
];

fn import_allowed(t: &str) -> bool {
    if ALLOWED_IMPORTS.iter().any(|a| t == *a) {
        return true;
    }

    if t.starts_with("from random import choice as ")
        || t.starts_with("from random import randint as ")
    {
        return true;
    }

    t.starts_with("from telethon.errors import")
        || t.starts_with("from telethon.tl.types import")
        || t.starts_with("from telethon.tl import")
        || t.starts_with("from hikkatl.errors import")
        || t.starts_with("from hikkatl.tl.types import")
        || t.starts_with("from hikkatl.tl import")
        || t.starts_with("from .. import")
}

#[derive(Debug)]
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




#[derive(Clone)]
enum BytesSource {

    Url(String),

    ReplyMedia,
}

#[derive(Default, Clone)]
struct Env {

    vars: HashMap<String, String>,

    arg_lists: Vec<String>,

    reply_vars: Vec<String>,

    msg_vars: Vec<String>,

    inline_vars: Vec<String>,

    bytes_vars: HashMap<String, BytesSource>,

    bytes_names: HashMap<String, String>,

    response_vars: HashMap<String, String>,

    media_vars: Vec<String>,

    choice_aliases: Vec<String>,

    helpers: Vec<String>,

    declared: Vec<String>,
    module_name: String,

    strings: HashMap<String, String>,

    config_defaults: HashMap<String, String>,
}

impl Env {
    fn resolve_expr(&self, expr: &str) -> Result<Seg> {
        let expr = expr.trim();

        if let Some(field) = expr
            .strip_prefix("message.")
            .or_else(|| expr.strip_prefix("event."))
            .filter(|f| f.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        {
            return Ok(Seg::Expr(
                match field {
                    "chat_id" | "to_id" | "input_chat" | "peer_id" => "ctx:chat_id()",
                    "sender_id" => "ctx:sender_id()",
                    "id" => "ctx:msg_id()",
                    "text" | "raw_text" | "message" => "ctx:text()",
                    "date" => "ctx:date()",
                    "out" | "outgoing" => "ctx:outgoing()",
                    _ => anyhow::bail!("message.{field} is not supported"),
                }
                .to_string(),
            ));
        }

        for prefix in ["self.strings[", "self.strings("] {
            if let Some(rest) = expr.strip_prefix(prefix) {
                let key = parse_plain_string(rest.trim_end_matches([']', ')']))?;
                if let Some(value) = self.strings.get(&key) {
                    return Ok(Seg::Lit(value.clone()));
                }
                return Ok(Seg::Expr(format!(
                    "(db.get(\"{}\", \"str_{}\") or \"\")",
                    lua_escape(&self.module_name),
                    lua_escape(&key)
                )));
            }
        }

        if let Some((var, field)) = expr.split_once('.') {
            if self.reply_vars.iter().any(|v| v == var.trim()) {
                return Ok(Seg::Expr(
                    match field {
                        "raw_text" | "message" | "text" => "ctx:reply_text()",
                        "sender_id" | "sender.id" => "ctx:reply_sender_id()",
                        "id" => "ctx:reply_id()",
                        "file" => "ctx:reply_has_media()",
                        "file.ext" => "ctx:reply_file_ext()",
                        "media.ttl_seconds" | "ttl_seconds" => "ctx:reply_ttl()",
                        "chat_id" | "to_id" => "ctx:chat_id()",
                        _ => anyhow::bail!("reply.{field} is not supported"),
                    }
                    .to_string(),
                ));
            }
            if self.media_vars.iter().any(|v| v == var.trim()) && field == "ttl_seconds" {
                return Ok(Seg::Expr("ctx:reply_ttl()".to_string()));
            }

            if self.msg_vars.iter().any(|v| v == var.trim()) {
                let lua_field = match field {
                    "raw_text" | "message" => "text",
                    "out" => "outgoing",
                    "to_id" | "input_chat" => "chat_id",
                    other => other,
                };
                return Ok(Seg::Expr(format!("{}.{}", var.trim(), lua_field)));
            }

            if let Some(key) = field
                .strip_prefix("['")
                .and_then(|f| f.strip_suffix("']"))
                .or_else(|| field.strip_prefix("[\"").and_then(|f| f.strip_suffix("\"]")))
            {
                return Ok(Seg::Expr(format!("{}.{}", var.trim(), key)));
            }
        }

        if let Some(open) = expr.find("['") {
            if expr.ends_with("']") {
                let var = expr[..open].trim();
                let key = &expr[open + 2..expr.len() - 2];
                if var.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    return Ok(Seg::Expr(format!("{var}.{key}")));
                }
            }
        }

        match expr {
            "None" => return Ok(Seg::Expr("nil".to_string())),
            "True" => return Ok(Seg::Expr("true".to_string())),
            "False" => return Ok(Seg::Expr("false".to_string())),
            _ => {}
        }

        if let Some(open) = expr.rfind('[') {
            if expr.ends_with(']') && expr[open..].contains(':') {
                let base = expr[..open].trim();
                let inner = &expr[open + 1..expr.len() - 1];
                let (from, to) = inner.split_once(':').unwrap();
                let from = if from.trim().is_empty() { "0" } else { from.trim() };
                let base_lua = expr_to_lua(base, self)
                    .or_else(|_| parse_string_expr(base, self))?;
                return Ok(Seg::Expr(if to.trim().is_empty() {
                    format!("tg.slice(tostring({base_lua}), {from})")
                } else {
                    format!("tg.slice(tostring({base_lua}), {from}, {})", to.trim())
                }));
            }
        }

        if let Some(pos) = expr.find(".format(") {
            if expr.ends_with(')') {
                let base = expr_to_lua(expr[..pos].trim(), self)
                    .or_else(|_| parse_string_expr(expr[..pos].trim(), self))?;
                let inner = &expr[pos + 8..expr.len() - 1];
                let mut lua_args = vec![format!("tostring({base})")];
                for arg in split_args(inner) {
                    lua_args.push(parse_string_expr(&arg, self)?);
                }
                return Ok(Seg::Expr(format!("tg.format({})", lua_args.join(", "))));
            }
        }

        if let Some(inner) = call_args(expr, "pyfiglet.figlet_format(") {
            let lua = expr_to_lua(inner.trim(), self)
                .or_else(|_| parse_string_expr(inner.trim(), self))?;
            return Ok(Seg::Expr(format!("tg.figlet(tostring({lua}))")));
        }

        if expr == "uuid.uuid4()" || expr == "str(uuid.uuid4())" {
            return Ok(Seg::Expr("tg.uuid()".to_string()));
        }

        if expr.starts_with("utils.get_chat_id(") {
            return Ok(Seg::Expr("ctx:chat_id()".to_string()));
        }

        for alias in &self.choice_aliases {
            if let Some(inner) = call_args(expr, &format!("{alias}(")) {
                let var = inner.trim();
                return Ok(Seg::Expr(format!("tg.choice({var})")));
            }
        }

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
                    let default = self
                        .config_defaults
                        .get(&key)
                        .map(|d| format!("\"{}\"", lua_escape(d)))
                        .unwrap_or_else(|| "\"\"".to_string());
                    return Ok(Seg::Expr(format!(
                        "(db.get(\"{}\", \"{}\") or {})",
                        lua_escape(&self.module_name),
                        lua_escape(&key),
                        default
                    )));
                }
            }
        }
        if expr == "args" && !self.vars.contains_key("args") {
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
        if expr.chars().all(|c| c.is_ascii_digit()) && !expr.is_empty() {
            return Ok(Seg::Expr(expr.to_string()));
        }
        if let Some(inner) = expr.strip_prefix("len(").and_then(|p| p.strip_suffix(')')) {
            if self.arg_lists.iter().any(|v| v == inner.trim()) {
                return Ok(Seg::Expr(
                    "(function() local n=0 for _ in ctx:args():gmatch(\"%S+\") do n=n+1 end return n end)()"
                        .to_string(),
                ));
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

        if let Some(pos) = expr.find(".replace(") {
            if expr.ends_with(')') {
                let base = expr_to_lua(expr[..pos].trim(), self)?;
                let inner = &expr[pos + 9..expr.len() - 1];
                let args = split_args(inner);
                if args.len() == 2 {
                    let a = parse_string_expr(&args[0], self)?;
                    let b = parse_string_expr(&args[1], self)?;
                    return Ok(Seg::Expr(format!(
                        "(tostring({base}):gsub({a}, function() return {b} end))"
                    )));
                }
            }
        }

        if let Some(inner) = expr.strip_prefix("str(").and_then(|p| p.strip_suffix(')')) {
            let lua = expr_to_lua(inner.trim(), self)
                .or_else(|_| parse_string_expr(inner.trim(), self))?;
            return Ok(Seg::Expr(format!("tostring({lua})")));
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



fn parse_strings_and_config(
    source: &str,
) -> (HashMap<String, String>, HashMap<String, String>) {
    let mut strings = HashMap::new();
    let mut config = HashMap::new();
    if let Some(pos) = source.find("strings") {
        if let Some(open) = source[pos..].find('{') {
            let body = &source[pos + open..];
            let mut depth = 0i32;
            let mut end = body.len();
            for (i, c) in body.char_indices() {
                match c {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            end = i;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let dict = &body[..end];
            for part in split_args(&dict[1..]) {
                if let Some((k, v)) = part.split_once(':') {
                    if let (Ok(key), Ok(value)) = (
                        parse_plain_string(k.trim()),
                        parse_plain_string(v.trim()),
                    ) {
                        strings.insert(key, value);
                    }
                }
            }
        }
    }
    let mut rest = source;
    while let Some(pos) = rest.find("ConfigValue(") {
        rest = &rest[pos + "ConfigValue(".len()..];
        let args = split_args(rest.split(')').next().unwrap_or(""));
        if args.len() >= 2 {
            if let (Ok(key), Ok(default)) = (
                parse_plain_string(args[0].trim()),
                parse_plain_string(args[1].trim()),
            ) {
                config.insert(key, default);
            }
        }
    }
    (strings, config)
}



fn logical_lines(raw: Vec<(usize, String)>) -> Vec<(usize, String)> {
    let mut out: Vec<(usize, String)> = Vec::new();
    for (indent, line) in raw {
        let balance = |text: &str| -> i32 {
            let mut depth = 0i32;
            let mut quote: Option<char> = None;
            let mut chars = text.chars().peekable();
            while let Some(c) = chars.next() {
                match quote {
                    Some(q) => {
                        if c == '\\' {
                            chars.next();
                        } else if c == q {
                            quote = None;
                        }
                    }
                    None => match c {
                        '"' | '\'' => quote = Some(c),
                        '(' | '[' | '{' => depth += 1,
                        ')' | ']' | '}' => depth -= 1,
                        _ => {}
                    },
                }
            }
            depth
        };
        if let Some(last) = out.last_mut() {
            if balance(&last.1) > 0 {
                last.1.push(' ');
                last.1.push_str(line.trim());
                continue;
            }
        }
        out.push((indent, line));
    }
    out
}

struct MethodBody {
    name: String,
    params: Vec<String>,
    lines: Vec<(usize, String)>,
    decorator_command: bool,
    decorator_watcher: bool,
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
    for (needle, reason) in FORBIDDEN {
        if source.contains(needle) {
            anyhow::bail!("module {reason} (`{needle}`)");
        }
    }
    let mut choice_aliases: Vec<String> = Vec::new();
    for line in source.lines() {
        let t = line.trim();
        if t.starts_with("import ") || t.starts_with("from ") {
            if !import_allowed(t) {
                anyhow::bail!(
                    "unsupported import: `{}` (library is not available in ElysRust)",
                    truncate(t)
                );
            }
            if let Some(alias) = t.strip_prefix("from random import choice as ") {
                choice_aliases.push(alias.trim().to_string());
            }
        }
        if t.starts_with("@loader.")
            && !matches!(
                t,
                "@loader.tds"
                    | "@loader.owner"
                    | "@loader.unrestricted"
                    | "@loader.sudo"
                    | "@loader.command()"
                    | "@loader.command"
                    | "@loader.watcher()"
                    | "@loader.watcher"
            )
            && !t.starts_with("@loader.command(")
            && !t.starts_with("@loader.watcher(")
        {
            anyhow::bail!("unsupported loader decorator: `{}`", truncate(t));
        }
    }

    let (strings, config_defaults) = parse_strings_and_config(source);
    let mut module_name: Option<String> = strings.get("name").map(|n| n.to_lowercase());
    let mut description: Option<String> = strings.get("name").cloned();
    for line in source.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("class ") {
            let name = rest
                .split(|c| c == '(' || c == ':' || c == ' ')
                .next()
                .unwrap_or("")
                .trim();
            if !name.is_empty() && module_name.is_none() {
                module_name = Some(name.trim_end_matches("Mod").to_lowercase());
            }
            if description.is_none() && !name.is_empty() {
                description = Some(name.to_string());
            }
        }
    }
    let mod_key = module_name.clone().unwrap_or_else(|| "py_module".to_string());
    let helper_names: Vec<String> = Vec::new();
    let _ = helper_names;
    let base_env = Env {
        module_name: mod_key.clone(),
        strings: strings.clone(),
        config_defaults: config_defaults.clone(),
        choice_aliases: choice_aliases.clone(),
        ..Default::default()
    };


    let lines: Vec<&str> = source.lines().collect();
    let mut methods: Vec<MethodBody> = Vec::new();
    let mut pending_command = false;
    let mut pending_watcher = false;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let t = line.trim();
        if t.starts_with("@loader.command") {
            pending_command = true;
            i += 1;
            continue;
        }
        if t.starts_with("@loader.watcher") {
            pending_watcher = true;
            i += 1;
            continue;
        }
        let def_rest = t
            .strip_prefix("async def ")
            .map(|r| (r, true))
            .or_else(|| t.strip_prefix("def ").map(|r| (r, false)));
        if let Some((rest, is_async)) = def_rest {
            let name = rest.split('(').next().unwrap_or("").trim().to_string();
            let params: Vec<String> = rest
                .split_once('(')
                .map(|(_, p)| {
                    p.trim_end_matches(':')
                        .trim_end_matches(')')
                        .split(',')
                        .map(|x| {
                            x.trim()
                                .split(':')
                                .next()
                                .unwrap_or("")
                                .split('=')
                                .next()
                                .unwrap_or("")
                                .trim()
                                .to_string()
                        })
                        .filter(|x| !x.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let def_indent = indent_of(line);
            i += 1;
            let mut body: Vec<(usize, String)> = Vec::new();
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
                body.push((indent_of(bline), bt.to_string()));
                i += 1;
            }
            if name == "register" {
                pending_command = false;
                pending_watcher = false;
                continue;
            }
            if !is_async && name != "__init__" && name != "init" {


            }
            methods.push(MethodBody {
                name,
                params,
                lines: logical_lines(body),
                decorator_command: pending_command,
                decorator_watcher: pending_watcher,
            });
            pending_command = false;
            pending_watcher = false;
            continue;
        }
        i += 1;
    }

    let mut helpers_lua: Vec<String> = Vec::new();
    let mut registrations: Vec<String> = Vec::new();
    let mut commands: Vec<String> = Vec::new();
    let mut has_watcher = false;
    let mut has_ready = false;

    for method in &methods {
        let name = method.name.as_str();
        if name == "__init__" || name == "init" {


            continue;
        }
        let is_command = method.decorator_command
            || (name.ends_with("cmd") && name.len() > 3);
        let is_watcher = method.decorator_watcher || name == "watcher";
        let is_ready = name == "client_ready";

        let msg_param = method
            .params
            .iter()
            .find(|p| *p != "self" && *p != "client" && *p != "db")
            .cloned();
        let mut body_lines = method.lines.clone();
        if let Some(param) = &msg_param {
            if param != "message" && param != "data" {
                for (_, bt) in body_lines.iter_mut() {
                    *bt = bt
                        .replace(&format!("{param}."), "message.")
                        .replace(
                            &format!("utils.answer({param},"),
                            "utils.answer(message,",
                        )
                        .replace(
                            &format!("utils.answer_file({param},"),
                            "utils.answer_file(message,",
                        )
                        .replace(
                            &format!("utils.get_args_raw({param})"),
                            "utils.get_args_raw(message)",
                        )
                        .replace(
                            &format!("utils.get_args({param})"),
                            "utils.get_args(message)",
                        );
                }
            }
        }
        let mut env = base_env.clone();
        env.helpers = methods
            .iter()
            .map(|m| m.name.clone())
            .filter(|n| {
                n != "__init__" && n != "init" && n != "client_ready" && n != "watcher"
            })
            .collect();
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
        for param in &method.params {
            if param != "self" && param != "client" && param != "db" {
                env.vars.insert(param.clone(), param.clone());
            }
        }
        let mut pos = 0usize;
        let min_indent = body_lines
            .first()
            .map(|(ind, _)| *ind)
            .unwrap_or(1);
        let (mut body_lua, saw_action) =
            translate_block(&body_lines, &mut pos, min_indent, &mut env)
                .map_err(|e| anyhow!("method `{name}`: {e:#}"))?;
        if !declared.is_empty() {
            body_lua.insert(0, format!("local {}", declared.join(", ")));
        }
        let body_text = body_lua
            .iter()
            .map(|a| format!("  {a}"))
            .collect::<Vec<_>>()
            .join("\n");
        if is_ready {
            has_ready = true;
            registrations.push(format!(
                "client_ready(function(ctx)\n{body_text}\nend)"
            ));
        } else if is_watcher {
            has_watcher = true;
            registrations.push(format!("watcher(function(ctx)\n{body_text}\nend)"));
        } else if is_command {
            let cmd = if name.ends_with("cmd") && name.len() > 3 {
                name[..name.len() - 3].to_lowercase()
            } else {
                name.to_lowercase()
            };
            if !saw_action {
                anyhow::bail!(
                    "command `{cmd}` has no supported action (edit/reply/answer/delete/send_file/inline)"
                );
            }
            commands.push(cmd.clone());
            registrations.push(format!(
                "command(\"{cmd}\", function(ctx)\n{body_text}\nend)"
            ));
        } else {


            let params: Vec<String> = method
                .params
                .iter()
                .filter(|p| *p != "self" && *p != "client" && *p != "db")
                .cloned()
                .collect();
            for param in &params {

                let _ = param;
            }
            helpers_lua.push(format!(
                "local function {name}({})\n{body_text}\nend",
                params.join(", ")
            ));
        }
    }
    if commands.is_empty() && !has_watcher && !has_ready {
        anyhow::bail!(
            "no *cmd command, watcher or client_ready found — not a Hikka/Heroku module"
        );
    }
    let mut lua = String::from("-- translated from a Hikka/Heroku .py module by ElysRust\n");
    if let Some(name) = &module_name {
        lua.push_str(&format!("-- module: {name}\n"));
    }
    for helper in helpers_lua {
        lua.push_str(&helper);
        lua.push('\n');
    }
    for reg in registrations {
        lua.push_str(&reg);
        lua.push('\n');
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



fn dest_expr(expr: &str, env: &Env) -> Result<String> {
    let expr = expr.trim();
    match expr {
        "message.to_id" | "message.chat_id" | "message.input_chat" | "event.to_id"
        | "event.chat_id" | "event.input_chat" => return Ok("ctx:chat_id()".to_string()),
        "'me'" | "\"me\"" | "'self'" | "\"self\"" => {
            return Ok("\"me\"".to_string())
        }
        _ => {}
    }
    if let Ok(lit) = parse_plain_string(expr) {
        return Ok(format!("\"{}\"", lua_escape(&lit)));
    }

    if let Ok(seg) = env.resolve_expr(expr) {
        return Ok(match seg {
            Seg::Lit(t) => format!("\"{}\"", lua_escape(&t)),
            Seg::Expr(e) => e,
        });
    }
    parse_string_expr(expr, env)
}

fn reply_to_expr(expr: &str, env: &Env) -> String {
    let expr = expr.trim();
    if expr == "None" {
        return "nil".to_string();
    }
    if env.reply_vars.iter().any(|v| v == expr) {
        return "ctx:reply_id()".to_string();
    }
    if expr == "message" || expr == "event" {
        return "ctx:msg_id()".to_string();
    }
    expr_to_lua(expr, env).unwrap_or_else(|_| "nil".to_string())
}


fn send_file_lua(args: &[String], env: &Env) -> Result<String> {
    if args.len() < 2 {
        anyhow::bail!("send_file needs a destination and a file");
    }
    let dest = dest_expr(&args[0], env)?;
    let file = args[1].trim();
    let mut caption = "\"\"".to_string();
    let mut reply_to = "nil".to_string();
    for arg in &args[2..] {
        if let Some(v) = arg.strip_prefix("caption=") {
            caption = parse_string_expr(v.trim(), env)?;
        } else if let Some(v) = arg.strip_prefix("reply_to=") {
            reply_to = reply_to_expr(v, env);
        } else if arg.starts_with("force_document=") || arg.starts_with("silent=") {

        } else {
            anyhow::bail!("unsupported send_file argument `{}`", truncate(arg));
        }
    }

    for suffix in [".result.document", ".result.photo", ".document", ".photo"] {
        if let Some(base) = file.strip_suffix(suffix) {
            if let Some(open) = base.rfind('[') {
                let var = base[..open].trim();
                let idx = base[open + 1..].trim_end_matches(']').trim();
                if env.inline_vars.iter().any(|v| v == var) {
                    let lua_idx = match idx.parse::<i64>() {
                        Ok(n) => (n + 1).to_string(),
                        Err(_) => format!("({} + 1)", expr_to_lua(idx, env)?),
                    };
                    return Ok(format!("tg.inline_click({dest}, {var}[{lua_idx}])"));
                }
            }
        }
    }

    if let Some(source) = env.bytes_vars.get(file) {
        return Ok(match source {
            BytesSource::Url(url) => {
                format!("tg.send_file_url({dest}, {url}, {caption}, {reply_to})")
            }
            BytesSource::ReplyMedia => {
                let filename = env
                    .bytes_names
                    .get(file)
                    .cloned()
                    .unwrap_or_else(|| "\"media.bin\"".to_string());
                format!(
                    "tg.reupload_media({dest}, ctx:chat_id(), ctx:reply_id(), {filename}, {caption})"
                )
            }
        });
    }
    let file_lua = parse_string_expr(file, env)
        .or_else(|_| expr_to_lua(file, env))?;
    Ok(format!(
        "tg.send_file({dest}, {file_lua}, {caption}, {reply_to})"
    ))
}


fn curl_to_http(rhs: &str, env: &Env) -> Result<Option<String>> {
    let inner = match call_args(rhs, "os.popen(") {
        Some(i) => i.trim().trim_end_matches(".read()").trim(),
        None => return Ok(None),
    };
    let inner = inner.strip_suffix(".read()").unwrap_or(inner).trim();

    let segs = parse_py_string(inner, env)?.0;
    let mut literal = String::new();
    let mut exprs: Vec<String> = Vec::new();
    for seg in &segs {
        match seg {
            Seg::Lit(t) => literal.push_str(t),
            Seg::Expr(e) => {
                literal.push_str("\u{1}");
                exprs.push(e.clone());
            }
        }
    }
    let cmd = literal.trim();
    let Some(rest) = cmd.strip_prefix("curl ") else {
        anyhow::bail!("os.popen is only mapped for curl calls: `{}`", truncate(rhs));
    };
    let mut url: Option<String> = None;
    let mut data: Option<String> = None;
    let mut tokens = rest.split_whitespace().peekable();
    while let Some(tok) = tokens.next() {
        match tok {
            "-s" | "--silent" | "-L" | "--location" => {}
            "-d" | "--data" | "--data-raw" => {
                data = tokens.next().map(|t| t.to_string());
            }
            "-X" | "--request" => {
                let _ = tokens.next();
            }
            t if t.starts_with('-') => {
                anyhow::bail!("curl flag `{t}` is not mapped (os.popen curl -> http)");
            }
            t => url = Some(t.to_string()),
        }
    }
    let url = url.ok_or_else(|| anyhow!("curl without URL is not mapped"))?;
    let url = if url.starts_with("http://") || url.starts_with("https://") {
        url
    } else {
        format!("https://{url}")
    };
    let fill = |template: &str, exprs: &[String]| -> String {
        let mut parts: Vec<String> = Vec::new();
        let mut rest = template;
        let mut idx = 0;
        while let Some(pos) = rest.find('\u{1}') {
            if pos > 0 {
                parts.push(format!("\"{}\"", lua_escape(&rest[..pos])));
            }
            if let Some(e) = exprs.get(idx) {
                parts.push(format!("tg.url_encode(tostring({e}))"));
                idx += 1;
            }
            rest = &rest[pos + 1..];
        }
        if !rest.is_empty() {
            parts.push(format!("\"{}\"", lua_escape(rest)));
        }
        if parts.is_empty() {
            "\"\"".to_string()
        } else {
            parts.join(" .. ")
        }
    };


    let url_exprs = url.matches('\u{1}').count();
    let url_lua = fill(&url, &exprs[..url_exprs.min(exprs.len())]);
    Ok(Some(match data {
        Some(data) => {
            let body = fill(&data, &exprs[url_exprs.min(exprs.len())..]);
            format!("(http.post({url_lua}, {body}) or \"\")")
        }
        None => format!("(http.get({url_lua}) or \"\")"),
    }))
}


fn translate_inline_index(var: &str, idx: &str, env: &Env) -> Result<String> {

    if let Some(inner) = idx.strip_prefix(&format!("{var}.index(")) {
        let inner = inner.strip_suffix(')').unwrap_or(inner);
        let chosen = expr_to_lua(inner, env)?;
        return Ok(format!(
            "(function() local __v = {chosen} for __i, __r in ipairs({var}) do if __r == __v then return __i end end return 1 end)()"
        ));
    }
    match idx.parse::<i64>() {
        Ok(n) => Ok((n + 1).to_string()),
        Err(_) => Ok(format!("({} + 1)", expr_to_lua(idx, env)?)),
    }
}


fn translate_raw_tl(stmt: &str, env: &Env) -> Result<String> {
    let peer_arg = |stmt: &str| -> Result<String> {
        for key in ["peer=", "id=", "channel=", "user_id="] {
            if let Some(pos) = stmt.find(key) {
                let rest = &stmt[pos + key.len()..];
                let value = rest.trim_end_matches(')').trim();
                return dest_expr(value, env);
            }
        }
        anyhow::bail!("raw TL call without a peer argument: `{}`", truncate(stmt))
    };
    if stmt.contains("ReportSpamRequest") {
        return Ok(format!("tg.report_spam({})", peer_arg(stmt)?));
    }
    if stmt.contains("contacts.BlockRequest") || stmt.contains("BlockRequest") && !stmt.contains("Unblock") {
        return Ok(format!("tg.block({})", peer_arg(stmt)?));
    }
    if stmt.contains("UnblockRequest") {
        return Ok(format!("tg.unblock({})", peer_arg(stmt)?));
    }
    if stmt.contains("JoinChannelRequest") {
        return Ok(format!("tg.join_chat({})", peer_arg(stmt)?));
    }
    if stmt.contains("LeaveChannelRequest") {
        return Ok(format!("tg.leave_chat({})", peer_arg(stmt)?));
    }
    anyhow::bail!(
        "raw TL call is not mapped: `{}` (mapped: ReportSpam, Block/Unblock, Join/LeaveChannel)",
        truncate(stmt)
    )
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
        let rest = rest.trim();
        if rest.starts_with("await ")
            || rest.starts_with("message.")
            || rest.starts_with("utils.answer")
        {
            let (line, action) = translate_statement(rest, env)?;
            let line = line.map(|l| format!("{l} return"));
            return Ok((line, action));
        }
        let expr = parse_string_expr(rest, env)
            .or_else(|_| expr_to_lua(rest, env))?;
        return Ok((Some(format!("return {expr}")), false));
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


    if let Some(eq) = find_assignment(bt) {
        let lhs = bt[..eq].trim();
        if lhs.starts_with("self.") && !lhs.contains('[') {
            return Ok((None, false));
        }
        if lhs.starts_with("self.config[") {
            let key = parse_plain_string(
                lhs.trim_start_matches("self.config[")
                    .trim_end_matches(']'),
            )?;
            let value = parse_string_expr(bt[eq + 1..].trim(), env)?;
            return Ok((
                Some(format!(
                    "db.set(\"{}\", \"{}\", {value})",
                    lua_escape(&env.module_name),
                    lua_escape(&key)
                )),
                false,
            ));
        }

        if let Some(var) = lhs.strip_suffix(".name") {
            if env.bytes_vars.contains_key(var.trim()) {
                let rhs = bt[eq + 1..].trim();
                let lua = if let Some((a, b)) = rhs.split_once(" or ") {
                    let a_lua = parse_string_expr(a.trim(), env)?;
                    let b_lua = parse_string_expr(b.trim(), env)?;
                    format!("(({a_lua}) ~= \"\" and ({a_lua}) or ({b_lua}))")
                } else {
                    parse_string_expr(rhs, env)?
                };
                env.bytes_names.insert(var.trim().to_string(), lua);
                return Ok((None, false));
            }
        }

    }
    if stmt.ends_with(".seek(0)") {
        return Ok((None, false));
    }

    if let Some(inner) = call_args(stmt, "utils.register_placeholder(") {
        let args = split_args(inner);
        if args.len() == 2 {
            let name = parse_plain_string(&args[0])?;
            let func = args[1].trim().trim_start_matches("self.");
            return Ok((
                Some(format!(
                    "tg.register_placeholder(\"{}\", {func})",
                    lua_escape(&name)
                )),
                false,
            ));
        }
    }

    if let Some(inner) = call_args(stmt, "message.react(") {
        let emoji = parse_string_expr(inner.trim(), env)?;
        return Ok((Some(format!("ctx:react({emoji})")), true));
    }

    if let Some(inner) = call_args(stmt, "utils.answer_file(") {
        let args = split_args(inner);
        if args.len() >= 2 {
            let mut send_args = vec!["ctx:chat_id()".to_string()];
            send_args.extend(args[1..].iter().cloned());

            let mut env2 = env.clone();
            let lua = send_file_lua(
                &std::iter::once("message.to_id".to_string())
                    .chain(args[1..].iter().cloned())
                    .collect::<Vec<_>>(),
                &mut env2,
            )?;
            let _ = send_args;
            return Ok((Some(format!("{lua} ctx:delete()")), true));
        }
    }

    for prefix in [
        "message.client.send_file(",
        "self.client.send_file(",
        "client.send_file(",
        "event.client.send_file(",
    ] {
        if let Some(inner) = call_args(stmt, prefix) {
            let args = split_args(inner);
            return Ok((Some(send_file_lua(&args, env)?), true));
        }
    }
    for prefix in [
        "message.client.send_message(",
        "self.client.send_message(",
        "client.send_message(",
        "event.client.send_message(",
    ] {
        if let Some(inner) = call_args(stmt, prefix) {
            let args = split_args(inner);
            if args.len() >= 2 {
                let dest = dest_expr(&args[0], env)?;
                let text = parse_string_expr(&args[1], env)?;
                return Ok((
                    Some(format!("tg.send_message({dest}, {text})")),
                    true,
                ));
            }
        }
    }

    if stmt.contains("async for") && stmt.contains(".forward_to(") {
        let lua = iter_messages_lua(stmt, env)?;
        let dest = dest_expr(
            stmt.rsplit(".forward_to(")
                .next()
                .unwrap_or("")
                .trim_end_matches(')'),
            env,
        )?;
        return Ok((
            Some(format!(
                "local __found = ({lua})[1] if not __found then error(\"not found\") end tg.forward(__found.chat_id, {dest}, {{__found.id}})"
            )),
            true,
        ));
    }

    if let Some(pos) = stmt.find(".forward_to(") {
        if stmt.ends_with(')') {
            let var = stmt[..pos].trim();
            let dest = dest_expr(&stmt[pos + 12..stmt.len() - 1], env)?;
            if env.reply_vars.iter().any(|v| v == var) {
                return Ok((
                    Some(format!(
                        "tg.forward(ctx:chat_id(), {dest}, {{ctx:reply_id()}})"
                    )),
                    true,
                ));
            }
            if var == "message" || var == "event" {
                return Ok((
                    Some(format!(
                        "tg.forward(ctx:chat_id(), {dest}, {{ctx:msg_id()}})"
                    )),
                    true,
                ));
            }
            if env.msg_vars.iter().any(|v| v == var) {
                return Ok((
                    Some(format!(
                        "tg.forward({var}.chat_id, {dest}, {{{var}.id}})"
                    )),
                    true,
                ));
            }
        }
    }

    if stmt.contains("functions.") && stmt.contains("Request(") {
        return Ok((Some(translate_raw_tl(stmt, env)?), true));
    }

    if let Some(pos) = stmt.rfind(".click(") {
        if stmt.ends_with(')') {
            let base = stmt[..pos].trim();
            let dest = dest_expr(&stmt[pos + 7..stmt.len() - 1], env)?;
            if let Some(open) = base.rfind('[') {
                let var = base[..open].trim();
                let idx = base[open + 1..].trim_end_matches(']').trim();
                if env.inline_vars.iter().any(|v| v == var) {
                    let lua_idx = translate_inline_index(var, idx, env)?;
                    return Ok((
                        Some(format!("tg.inline_click({dest}, {var}[{lua_idx}])")),
                        true,
                    ));
                }
            }
            if env.msg_vars.iter().any(|v| v == base) || env.inline_vars.iter().any(|v| v == base) {
                return Ok((
                    Some(format!("tg.inline_click({dest}, {base})")),
                    true,
                ));
            }
        }
    }

    if let Some(inner) = call_args(stmt, "os.remove(") {
        let path = parse_string_expr(inner.trim(), env)?;
        return Ok((Some(format!("os.remove({path})")), false));
    }

    if let Some(pos) = stmt.find(".save(") {
        if stmt.ends_with(')') {
            let var = stmt[..pos].trim();
            if let Some(marker) = env.vars.get(var).cloned() {
                if let Some(data) = marker.strip_prefix("__barcode__") {
                    let args = split_args(&stmt[pos + 6..stmt.len() - 1]);
                    let filename = parse_string_expr(&args[0], env)?;
                    return Ok((
                        Some(format!("tg.barcode_png(tostring({data}), {filename})")),
                        false,
                    ));
                }
            }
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
            if args.is_empty() {
                anyhow::bail!("unsupported arguments in `{}`", truncate(bt));
            }

            if let Some(file_arg) = args.iter().find(|a| a.starts_with("file=")) {
                let file = file_arg.trim_start_matches("file=").trim().to_string();
                let caption = if args[0].contains('=') {
                    "\"\"".to_string()
                } else {
                    parse_string_expr(&args[0], env)?
                };
                let lua = send_file_lua(
                    &[
                        "message.to_id".to_string(),
                        file,
                        format!("caption={caption}"),
                    ],
                    env,
                )?;
                return Ok((Some(lua), true));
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
        if let Some(file_arg) = args.iter().find(|a| a.starts_with("file=")) {
            let file = file_arg.trim_start_matches("file=").trim().to_string();
            let caption = parse_string_expr(&args[1], env)?;
            let lua = send_file_lua(
                &[
                    "message.to_id".to_string(),
                    file,
                    format!("caption={caption}"),
                ],
                env,
            )?;
            return Ok((Some(format!("{lua} ctx:delete()")), true));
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


    {
        let call = stmt.strip_prefix("self.").unwrap_or(stmt);
        if let Some(open) = call.find('(') {
            let fname = call[..open].trim();
            if env.helpers.iter().any(|h| h == fname) && call.ends_with(')') {
                let args = split_args(&call[open + 1..call.len() - 1]);
                let mut lua_args = Vec::new();
                for arg in &args {
                    lua_args.push(parse_string_expr(arg, env)?);
                }
                return Ok((
                    Some(format!("{fname}({})", lua_args.join(", "))),
                    false,
                ));
            }
        }
    }
    anyhow::bail!(
        "unsupported line in module body: `{}`",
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



fn iter_messages_lua(rhs: &str, env: &Env) -> Result<String> {
    let is_participants = rhs.contains("iter_participants(");
    let open = rhs
        .find("iter_messages(")
        .map(|p| p + "iter_messages(".len())
        .or_else(|| {
            rhs.find("iter_participants(")
                .map(|p| p + "iter_participants(".len())
        })
        .ok_or_else(|| anyhow!("iter_messages call not found"))?;
    let rest = &rhs[open..];
    let close = {
        let mut depth = 1i32;
        let mut found = None;
        for (i, c) in rest.char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        found = Some(i);
                        break;
                    }
                }
                _ => {}
            }
        }
        found.ok_or_else(|| anyhow!("bad iter_messages call"))?
    };
    let args = split_args(&rest[..close]);
    if args.is_empty() {
        anyhow::bail!("iter_messages needs a chat");
    }
    let dest = dest_expr(&args[0], env)?;
    let mut limit = "100".to_string();
    let mut search: Option<String> = None;
    for arg in &args[1..] {
        if let Some(v) = arg.strip_prefix("limit=") {
            limit = v.trim().to_string();
        } else if let Some(v) = arg.strip_prefix("search=") {
            search = Some(parse_string_expr(v.trim(), env)?);
        } else if arg.starts_with("reverse=") || arg.starts_with("offset_id=") {

        } else {
            anyhow::bail!("unsupported iter_messages argument `{}`", truncate(arg));
        }
    }
    Ok(if is_participants {
        format!("tg.participants({dest}, {limit})")
    } else if let Some(query) = search {
        format!("tg.search({dest}, {query}, {limit})")
    } else {
        format!("tg.history({dest}, {limit})")
    })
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

    for prefix in [
        "message.client.inline_query(",
        "self.client.inline_query(",
        "client.inline_query(",
        "event.client.inline_query(",
    ] {
        if let Some(inner) = call_args(rhs, prefix) {
            let args = split_args(inner);
            if args.len() < 2 {
                anyhow::bail!("inline_query needs a bot and a query");
            }
            let bot = dest_expr(&args[0], env)?;
            let query = parse_string_expr(&args[1], env)?;
            env.inline_vars.push(var.to_string());
            env.vars.insert(var.to_string(), var.to_string());
            return Ok((
                Some(format!(
                    "{var} = tg.inline({bot}, {query}, ctx:chat_id())"
                )),
                false,
            ));
        }
    }

    if rhs.contains("iter_messages(") || rhs.contains("iter_participants(") {
        let lua = iter_messages_lua(rhs, env)?;
        env.vars.insert(var.to_string(), var.to_string());
        return Ok((Some(format!("{var} = {lua}")), false));
    }

    for (prefix, tg_fn) in [
        ("message.client.get_messages(", "get_messages"),
        ("self.client.get_messages(", "get_messages"),
        ("client.get_messages(", "get_messages"),
        ("message.client.get_message(", "get_message"),
        ("client.get_message(", "get_message"),
    ] {
        if let Some(inner) = call_args(rhs, prefix) {
            let args = split_args(inner);
            if args.len() < 2 {
                anyhow::bail!("get_messages needs a chat and message ids");
            }
            let dest = dest_expr(&args[0], env)?;
            let ids = args[1].trim().trim_start_matches("ids=");
            let ids_lua = if ids.starts_with('[') {
                let items = split_args(ids.trim_start_matches('[').trim_end_matches(']'));
                format!("{{{}}}", items.join(", "))
            } else {
                expr_to_lua(ids, env)?
            };
            env.msg_vars.push(var.to_string());
            env.vars.insert(var.to_string(), var.to_string());
            return Ok((
                Some(format!("{var} = tg.{tg_fn}({dest}, {ids_lua})")),
                false,
            ));
        }
    }

    for prefix in [
        "message.client.get_entity(",
        "self.client.get_entity(",
        "client.get_entity(",
    ] {
        if let Some(inner) = call_args(rhs, prefix) {
            let dest = dest_expr(inner.trim(), env)?;
            env.msg_vars.push(var.to_string());
            env.vars.insert(var.to_string(), var.to_string());
            return Ok((Some(format!("{var} = tg.resolve({dest})")), false));
        }
    }
    if rhs.contains("client.get_me(") {
        env.msg_vars.push(var.to_string());
        env.vars.insert(var.to_string(), var.to_string());
        return Ok((Some(format!("{var} = tg.me()")), false));
    }

    if rhs.contains(".download_media(") {
        env.bytes_vars
            .insert(var.to_string(), BytesSource::ReplyMedia);
        env.vars.insert(var.to_string(), var.to_string());
        return Ok((Some(format!("{var} = true")), false));
    }

    for prefix in ["io.BytesIO(", "BytesIO("] {
        if let Some(inner) = call_args(rhs, prefix) {
            let inner = inner.trim();
            if let Some(source) = env.bytes_vars.get(inner).cloned() {
                env.bytes_vars.insert(var.to_string(), source);
            } else if let Some(resp) = inner.strip_suffix(".content") {
                if let Some(url) = env.response_vars.get(resp.trim()).cloned() {
                    env.bytes_vars.insert(var.to_string(), BytesSource::Url(url));
                } else {
                    anyhow::bail!("BytesIO of an unknown response is not supported");
                }
            } else {
                anyhow::bail!("BytesIO(...) source is not supported: `{}`", truncate(rhs));
            }
            env.vars.insert(var.to_string(), var.to_string());
            return Ok((Some(format!("{var} = true")), false));
        }
    }

    if env
        .reply_vars
        .iter()
        .any(|v| rhs == format!("{v}.media"))
    {
        env.media_vars.push(var.to_string());
        env.vars.insert(var.to_string(), var.to_string());
        return Ok((Some(format!("{var} = true")), false));
    }

    if matches!(
        rhs,
        "message.input_chat" | "message.to_id" | "message.chat_id" | "event.input_chat"
            | "event.to_id" | "event.chat_id"
    ) {
        env.vars.insert(var.to_string(), var.to_string());
        return Ok((Some(format!("{var} = ctx:chat_id()")), false));
    }

    if rhs.starts_with("os.popen(") {
        if let Some(lua) = curl_to_http(rhs, env)? {
            env.vars.insert(var.to_string(), var.to_string());
            return Ok((Some(format!("{var} = {lua}")), false));
        }
    }

    if let Some(inner) = call_args(rhs, "barcode.get(") {
        let args = split_args(inner);
        if args.len() < 2 {
            anyhow::bail!("barcode.get needs a type and data");
        }
        let kind = parse_plain_string(&args[0])?;
        if kind != "code128" {
            anyhow::bail!("barcode type `{kind}` is not supported (only code128)");
        }
        let data = parse_string_expr(&args[1], env)?;
        env.vars
            .insert(var.to_string(), format!("__barcode__{data}"));
        return Ok((Some(format!("{var} = true")), false));
    }

    if rhs.starts_with('{') && rhs.ends_with('}') {
        env.vars.insert(var.to_string(), var.to_string());
        return Ok((Some(format!("{var} = {{}}")), false));
    }

    if rhs.starts_with('[') && rhs.ends_with(']') && !rhs.contains("async for") {
        let items = split_args(&rhs[1..rhs.len() - 1]);
        let lua_items: Vec<String> = items
            .iter()
            .map(|it| parse_string_expr(it, env))
            .collect::<Result<Vec<_>>>()?;
        env.vars.insert(var.to_string(), var.to_string());
        return Ok((
            Some(format!("{var} = {{{}}}", lua_items.join(", "))),
            false,
        ));
    }

    for (prefix, method) in [("get(", "get"), ("post(", "post")] {
        if let Some(inner) = call_args(rhs, prefix) {
            let args = split_args(inner);
            if !args.is_empty() {
                let url = parse_string_expr(&args[0], env)
                    .or_else(|_| expr_to_lua(&args[0], env))?;
                env.response_vars.insert(var.to_string(), url);
                env.vars.insert(var.to_string(), var.to_string());
                let _ = method;
                return Ok((Some(format!("{var} = true")), false));
            }
        }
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

    {
        let call = rhs.strip_prefix("self.").unwrap_or(rhs);
        if let Some(open) = call.find('(') {
            let fname = call[..open].trim();
            if env.helpers.iter().any(|h| h == fname) && call.ends_with(')') {
                let args = split_args(&call[open + 1..call.len() - 1]);
                let mut lua_args = Vec::new();
                for arg in &args {
                    lua_args.push(parse_string_expr(arg, env)?);
                }
                env.vars.insert(var.to_string(), var.to_string());
                return Ok((
                    Some(format!("{var} = {fname}({})", lua_args.join(", "))),
                    false,
                ));
            }
        }
    }

    let expr = parse_string_expr(rhs, env)
        .map_err(|e| anyhow!("unsupported assignment `{var} = ...`: {e:#}"))?;
    env.vars.insert(var.to_string(), var.to_string());
    Ok((Some(format!("{var} = {expr}")), false))
}


fn translate_condition(cond: &str, env: &Env) -> Result<String> {
    let cond = cond.trim();
    for (op, lua_op) in [(" and ", " and "), (" or ", " or ")] {
        if let Some((a, b)) = cond.split_once(op) {
            return Ok(format!(
                "({}){lua_op}({})",
                translate_condition(a, env)?,
                translate_condition(b, env)?
            ));
        }
    }
    if let Some(rest) = cond.strip_prefix("not ") {
        return Ok(format!("not ({})", translate_condition(rest, env)?));
    }
    if let Some((var, range_part)) = cond.split_once(" in range(") {
        let inner = range_part.trim_end_matches(')');
        let bounds = split_args(inner);
        if bounds.len() == 2 {
            let var_lua = expr_to_lua(var.trim(), env)?;
            return Ok(format!(
                "((tonumber({var_lua}) or -1) >= {} and (tonumber({var_lua}) or -1) < {})",
                bounds[0].trim(),
                bounds[1].trim()
            ));
        }
    }

    for (needle, neg) in [(" not in ", true), (" in ", false)] {
        if let Some((var, list)) = cond.split_once(needle) {
            if !list.trim().starts_with('[') {
                continue;
            }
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

    if let Some((var, field)) = cond.split_once('.') {
        if env.reply_vars.iter().any(|v| v == var.trim()) && field == "file" {
            return Ok("ctx:reply_has_media()".to_string());
        }
        if field == "ttl_seconds"
            && (env.media_vars.iter().any(|v| v == var.trim())
                || env.reply_vars.iter().any(|v| v == var.trim()))
        {
            return Ok("(ctx:reply_ttl() ~= 0)".to_string());
        }
        if field == "ok" {
            if let Some(url) = env.response_vars.get(var.trim()) {
                return Ok(format!(
                    "(tg.http_status({url}) > 0 and tg.http_status({url}) < 400)"
                ));
            }
        }
    }

    if let Some((needle, haystack)) = cond.split_once(" in ") {
        if needle.trim().starts_with(['"', '\'']) {
            let needle_lua = parse_string_expr(needle.trim(), env)?;
            let hay_lua = expr_to_lua(haystack.trim(), env)
                .or_else(|_| parse_string_expr(haystack.trim(), env))?;
            return Ok(format!(
                "(tostring({hay_lua}):find({needle_lua}, 1, true) ~= nil)"
            ));
        }
    }

    for (suffix, lua) in [
        (".startswith(", "startswith"),
        (".endswith(", "endswith"),
    ] {
        if let Some(pos) = cond.find(suffix) {
            if cond.ends_with(')') {
                let base = expr_to_lua(cond[..pos].trim(), env)
                    .or_else(|_| parse_string_expr(cond[..pos].trim(), env))?;
                let needle =
                    parse_string_expr(&cond[pos + suffix.len()..cond.len() - 1], env)?;
                return Ok(if lua == "startswith" {
                    format!("(tostring({base}):sub(1, #{needle}) == {needle})")
                } else {
                    format!("(tostring({base}):sub(-#{needle}) == {needle})")
                });
            }
        }
    }

    if env.reply_vars.iter().any(|v| v == cond) {
        return Ok("(ctx:reply_id() ~= 0)".to_string());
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

        if bt.starts_with("if ") && !bt.ends_with(':') {
            if let Some((cond, inline)) = bt[3..].split_once(": ") {
                let cond_lua = translate_condition(cond.trim(), env)?;
                let (line, act) = translate_statement(inline.trim(), env)?;
                saw_action = saw_action || act;
                out.push(format!("if {cond_lua} then"));
                if let Some(l) = line {
                    out.push(format!("  {l}"));
                }
                out.push("end".to_string());
                continue;
            }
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

        if let Some(rest) = bt
            .strip_prefix("async for ")
            .and_then(|c| c.strip_suffix(':'))
        {
            let (var, _iter) = rest
                .split_once(" in ")
                .ok_or_else(|| anyhow!("unsupported async for: `{}`", truncate(&bt)))?;
            let var = var.trim().to_string();
            let lua = iter_messages_lua(rest, env)?;
            env.msg_vars.push(var.clone());
            env.vars.insert(var.clone(), var.clone());
            let (inner, act) = translate_block(lines, pos, indent + 1, env)?;
            saw_action = saw_action || act;
            out.push(format!("for _, {var} in ipairs({lua}) do"));
            out.extend(inner.into_iter().map(|l| format!("  {l}")));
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
            } else if env.inline_vars.iter().any(|v| v == iter)
                || env.msg_vars.iter().any(|v| v == iter)
            {
                env.msg_vars.push(var.to_string());
                format!("for _, {var} in ipairs({iter}) do")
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


#[cfg(test)]
mod tests {
    use super::translate_py;

    #[test]
    fn inline_click_and_curl() {
        let src = r#"
import os
from .. import loader, utils
from random import choice as pick

class PicMod(loader.Module):
    strings = {'name': 'Pic'}
    async def piccmd(self, event):
        args = utils.get_args_raw(event)
        reslt = await event.client.inline_query('pic', args)
        await reslt[reslt.index(pick(reslt))].click(event.to_id)
    async def lgtcmd(self, message):
        args = utils.get_args_raw(message)
        if not args: return await message.edit("no args")
        link = os.popen(f"curl verylegit.link/sketchify -d long_url={args}").read()
        await message.edit(f"Link: {link}")
"#;
        let t = translate_py(src).unwrap();
        assert!(t.lua.contains("tg.inline("), "{}", t.lua);
        assert!(t.lua.contains("tg.inline_click("), "{}", t.lua);
        assert!(t.lua.contains("http.post("), "{}", t.lua);
        assert_eq!(t.commands, vec!["pic".to_string(), "lgt".to_string()]);
    }

    #[test]
    fn watcher_ready_placeholder() {
        let src = r#"
from .. import loader, utils

class PingEmoji(loader.Module):
    strings = {"name": "PingEmoji"}
    def __init__(self):
        self.config = loader.ModuleConfig(
            loader.ConfigValue("emoji", "X", "Ping Emoji")
        )
    async def client_ready(self, client, db):
        self._client = client
        utils.register_placeholder("ping_emoji", self.get_emoji)
    async def get_emoji(self, data):
        if data['ping'] > 300:
            return self.config['emoji']
        else:
            return ""
    async def watcher(self, message):
        if "hello" in message.text:
            await message.react("🔥")
"#;
        let t = translate_py(src).unwrap();
        assert!(t.lua.contains("client_ready(function(ctx)"), "{}", t.lua);
        assert!(t.lua.contains("watcher(function(ctx)"), "{}", t.lua);
        assert!(t.lua.contains("register_placeholder"), "{}", t.lua);
        assert!(t.lua.contains("data.ping"), "{}", t.lua);
    }

    #[test]
    fn iter_search_forward_and_report() {
        let src = r#"
from .. import loader, utils
from telethon import functions

class SearchMod(loader.Module):
    strings = {'name': 'SearchModules'}
    async def searchcmd(self, message):
        title = utils.get_args_raw(message)
        chat = message.input_chat
        await [i async for i in message.client.iter_messages("ftgmodulesbyfl1yd", search=title)][0].forward_to(chat)
        await message.delete()
    async def reportcmd(self, message):
        reply = await message.get_reply_message()
        if reply:
            await message.client(functions.messages.ReportSpamRequest(peer=reply.sender.id))
            await message.edit("reported")
"#;
        let t = translate_py(src).unwrap();
        assert!(t.lua.contains("tg.search("), "{}", t.lua);
        assert!(t.lua.contains("tg.forward("), "{}", t.lua);
        assert!(t.lua.contains("tg.report_spam(ctx:reply_sender_id())"), "{}", t.lua);
    }

    #[test]
    fn unknown_library_rejected() {
        let src = "import PIL\nfrom .. import loader\nclass XMod(loader.Module):\n    async def xcmd(self, message):\n        await message.edit('x')\n";
        let err = translate_py(src).unwrap_err();
        assert!(format!("{err:#}").contains("PIL"));
    }
}
