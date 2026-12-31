const BUILTIN_MODULES: &[(&str, &str)] = &[
    ("AutoFarm", "autofarm"),
    ("DeleteAllSms", "deleteallsms"),
    ("Stats", "stats"),
    ("ElysBackup", "backupdb | backupmods | backupall | set_backup_period"),
    ("Updater", "update | rollback"),
    ("ElysSecurity", "security | ownerlist | verify"),
    ("APIRatelimiter", "api_fw_protection | suspend_api_protect"),
    ("ElysSetup", "setup | settings"),
];

fn db_read(state: &State) -> serde_json::Value {
    std::fs::read_to_string(&state.db_path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| serde_json::json!({}))
}
fn db_write(state: &State, v: &serde_json::Value) {
    let path = &state.db_path;
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, serde_json::to_string_pretty(v).unwrap_or_default()).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        let _ = std::fs::rename(&tmp, path);
    }
}
fn db_get(state: &State, module: &str, key: &str) -> Option<serde_json::Value> {
    db_read(state).get(module)?.get(key).cloned()
}
fn db_set(state: &State, module: &str, key: &str, value: serde_json::Value) {

    let _guard = modules::db_lock().lock().unwrap();
    let mut root = db_read(state);
    if !root.is_object() {
        root = serde_json::json!({});
    }
    let entry = root
        .as_object_mut()
        .unwrap()
        .entry(module.to_string())
        .or_insert_with(|| serde_json::json!({}));
    if value.is_null() {
        if let Some(o) = entry.as_object_mut() {
            o.remove(key);
        }
    } else if let Some(o) = entry.as_object_mut() {
        o.insert(key.to_string(), value);
    }
    db_write(state, &root);
}
fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
fn rand_range(lo: i64, hi: i64) -> i64 {
    if hi <= lo {
        return lo;
    }
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0)
        ^ (std::process::id() as u64) << 17;
    lo + (seed % ((hi - lo + 1) as u64)) as i64
}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
struct Infra {
    bot_token: Option<String>,
    bot_username: Option<String>,
    forum_channel_id: Option<i64>,
    backup_topic_id: Option<i64>,
    folder_id: Option<i64>,
    own: bool,
}
fn load_infra(path: &std::path::Path, cfg: &Config) -> Infra {
    if let Ok(text) = std::fs::read_to_string(path) {
        if let Ok(infra) = toml::from_str::<Infra>(&text) {
            if infra.bot_token.is_some() || infra.forum_channel_id.is_some() {
                return infra;
            }
        }
    }
    Infra {
        bot_token: cfg.bot_token.clone(),
        bot_username: None,
        forum_channel_id: cfg.forum_channel_id,
        backup_topic_id: cfg.backup_topic_id,
        folder_id: None,
        own: false,
    }
}
fn save_infra(state: &State) {
    let infra = state.infra.lock().unwrap().clone();
    if let Ok(text) = toml::to_string(&infra) {
        let tmp = state.infra_path.with_extension("toml.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
            }
            let _ = std::fs::rename(&tmp, &state.infra_path);
        }
    }
}
fn infra_of(state: &State) -> Infra {
    state.infra.lock().unwrap().clone()
}

fn setting_prefix(state: &State) -> String {
    db_get(state, "settings", "prefix")
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| state.cfg.prefix.clone())
}
fn setting_rate_limit(state: &State) -> usize {
    db_get(state, "settings", "rate_limit")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize)
        .unwrap_or(30)
}
fn ensure_base_settings(state: &State) {
    if db_get(state, "settings", "prefix").is_none() {
        db_set(state, "settings", "prefix", serde_json::json!(state.cfg.prefix));
    }
    if db_get(state, "settings", "rate_limit").is_none() {
        db_set(state, "settings", "rate_limit", serde_json::json!(30));
    }
    if db_get(state, "api_protection", "enabled").is_none() {
        db_set(state, "api_protection", "enabled", serde_json::json!(true));
    }
    if db_get(state, "backup", "period").is_none() {
        db_set(state, "backup", "period", serde_json::json!(24 * 3600));
        if db_get(state, "backup", "last_backup").is_none() {
            db_set(state, "backup", "last_backup", serde_json::json!(now_unix()));
        }
    }
}

async fn botfather_wait_reply(
    state: &State,
    peer: PeerRef,
    after_id: i32,
    timeout_secs: u64,
) -> Option<(i32, String)> {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        let mut iter = state.client.iter_messages(peer).limit(5);
        let mut found: Option<(i32, String)> = None;
        loop {
            match iter.next().await {
                Ok(Some(m)) => {
                    if m.id() > after_id && !m.outgoing() {
                        let cand = (m.id(), m.text().to_string());
                        if found.as_ref().map(|(id, _)| cand.0 > *id).unwrap_or(true) {
                            found = Some(cand);
                        }
                    }
                }
                _ => break,
            }
        }
        if found.is_some() {
            return found;
        }
        if Instant::now() > deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}
fn parse_bot_token(text: &str) -> Option<String> {
    for word in text.split(|c: char| c.is_whitespace() || c == '`') {
        let w = word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != ':' && c != '-' && c != '_');
        if let Some((id, secret)) = w.split_once(':') {
            if id.len() >= 8
                && id.chars().all(|c| c.is_ascii_digit())
                && secret.len() >= 30
                && secret.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                return Some(w.to_string());
            }
        }
    }
    None
}
fn updates_channel(updates: &tl::enums::Updates) -> Option<(i64, i64)> {
    let chats = match updates {
        tl::enums::Updates::Updates(u) => &u.chats,
        tl::enums::Updates::Combined(u) => &u.chats,
        _ => return None,
    };
    for chat in chats {
        if let tl::enums::Chat::Channel(c) = chat {
            if let Some(hash) = c.access_hash {
                return Some((c.id, hash));
            }
        }
    }
    None
}
fn updates_first_message_id(updates: &tl::enums::Updates) -> Option<i32> {
    let list = match updates {
        tl::enums::Updates::Updates(u) => &u.updates,
        tl::enums::Updates::Combined(u) => &u.updates,
        _ => return None,
    };
    for upd in list {
        let msg = match upd {
            tl::enums::Update::NewChannelMessage(u) => Some(&u.message),
            tl::enums::Update::NewMessage(u) => Some(&u.message),
            _ => None,
        };
        if let Some(tl::enums::Message::Message(m)) = msg {
            return Some(m.id);
        }
    }
    None
}

async fn run_setup(state: &State) -> Result<String, String> {
    {
        let infra = infra_of(state);
        if infra.own && infra.bot_token.is_some() && infra.forum_channel_id.is_some() {
            return Ok(format!(
                "Своя инфраструктура уже настроена: бот @{}, форум {}, папка {}. Ничего не пересоздавал.",
                infra.bot_username.clone().unwrap_or_else(|| "?".into()),
                infra.forum_channel_id.unwrap_or(0),
                infra.folder_id.map(|f| f.to_string()).unwrap_or_else(|| "—".into())
            ));
        }
    }
    let father = state
        .client
        .resolve_username("BotFather")
        .await
        .map_err(|e| format!("BotFather resolve: {e}"))?
        .ok_or("BotFather не найден")?;
    let father_ref = father
        .to_ref()
        .await
        .map_err(|e| format!("BotFather ref: {e}"))?
        .ok_or("BotFather ref недоступен")?;
    let mut last_id = 0i32;
    {
        let mut iter = state.client.iter_messages(father_ref).limit(1);
        if let Ok(Some(m)) = iter.next().await {
            last_id = m.id();
        }
    }
    let send = |text: String| {
        let client = state.client.clone();
        async move {
            client
                .send_message(father_ref, text)
                .await
                .map_err(|e| format!("BotFather send: {e}"))
        }
    };
    send("/newbot".to_string()).await?;
    let (id, text) = botfather_wait_reply(state, father_ref, last_id, 60)
        .await
        .ok_or("BotFather не ответил на /newbot")?;
    last_id = id;
    if text.to_lowercase().contains("too many") || text.to_lowercase().contains("limit") {
        return Err(format!("BotFather отказал (лимит ботов?): {}", text.chars().take(200).collect::<String>()));
    }
    send("ElysRust Helper".to_string()).await?;
    let (id, _text) = botfather_wait_reply(state, father_ref, last_id, 60)
        .await
        .ok_or("BotFather не ответил на имя бота")?;
    last_id = id;
    let mut bot_token: Option<String> = None;
    let mut bot_username = String::new();
    for _attempt in 0..6 {
        let suffix = rand_range(100000, 999999);
        bot_username = format!("elysrust_{suffix}_bot");
        send(bot_username.clone()).await?;
        let (id, text) = botfather_wait_reply(state, father_ref, last_id, 60)
            .await
            .ok_or("BotFather не ответил на username")?;
        last_id = id;
        if let Some(token) = parse_bot_token(&text) {
            bot_token = Some(token);
            break;
        }
        let low = text.to_lowercase();
        if low.contains("too many") || low.contains("limit") {
            return Err(format!("BotFather отказал (лимит ботов?): {}", text.chars().take(200).collect::<String>()));
        }
    }
    let bot_token = bot_token.ok_or("BotFather не выдал токен после 6 попыток username")?;
    let bot_peer = state
        .client
        .resolve_username(&bot_username)
        .await
        .map_err(|e| format!("bot resolve: {e}"))?
        .ok_or("новый бот не резолвится")?;
    let bot_ref = bot_peer
        .to_ref()
        .await
        .map_err(|e| format!("bot ref: {e}"))?
        .ok_or("bot ref недоступен")?;
    let created = state
        .client
        .invoke(&tl::functions::channels::CreateChannel {
            broadcast: false,
            megagroup: true,
            for_import: false,
            forum: true,
            title: "ElysRust".to_string(),
            about: "ElysRust: бэкапы и служебные сообщения юзербота".to_string(),
            geo_point: None,
            address: None,
            ttl_period: None,
        })
        .await
        .map_err(|e| format!("create forum: {e}"))?;
    let (forum_id, forum_hash) = updates_channel(&created).ok_or("форум создан, но id/hash не найдены в ответе")?;
    let forum_ref = PeerRef {
        id: PeerId::channel_unchecked(forum_id),
        auth: grammers_session::types::PeerAuth::from_hash(forum_hash),
    };
    state.peers.lock().unwrap().insert(forum_ref.id, forum_ref);
    let _ = state
        .client
        .invoke(&tl::functions::channels::InviteToChannel {
            channel: forum_ref.into(),
            users: vec![bot_ref.into()],
        })
        .await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let rights = tl::types::ChatAdminRights {
        change_info: true,
        post_messages: true,
        edit_messages: true,
        delete_messages: true,
        ban_users: true,
        invite_users: true,
        pin_messages: true,
        add_admins: false,
        anonymous: false,
        manage_call: true,
        other: true,
        manage_topics: true,
        post_stories: true,
        edit_stories: true,
        delete_stories: true,
        manage_direct_messages: true,
        manage_ranks: false,
        manage_linked_peers: false,
        manage_welcome_messages: false,
    };
    state
        .client
        .invoke(&tl::functions::channels::EditAdmin {
            channel: forum_ref.into(),
            user_id: bot_ref.into(),
            admin_rights: tl::enums::ChatAdminRights::Rights(rights),
            rank: Some("helper".to_string()),
        })
        .await
        .map_err(|e| format!("bot admin: {e}"))?;
    let topic_updates = state
        .client
        .invoke(&tl::functions::messages::CreateForumTopic {
            title_missing: false,
            peer: forum_ref.into(),
            title: "Backups".to_string(),
            icon_color: None,
            icon_emoji_id: None,
            random_id: rand_range(1, i64::MAX / 2),
            send_as: None,
        })
        .await
        .map_err(|e| format!("create topic: {e}"))?;
    let topic_id = updates_first_message_id(&topic_updates).map(|id| id as i64);
    let mut folder_id: Option<i64> = None;
    if let Ok(tl::enums::messages::DialogFilters::Filters(filters)) = state
        .client
        .invoke(&tl::functions::messages::GetDialogFilters {})
        .await
    {
        let used: Vec<i32> = filters
            .filters
            .iter()
            .filter_map(|f| match f {
                tl::enums::DialogFilter::Filter(d) => Some(d.id),
                _ => None,
            })
            .collect();
        let free = (2..255).find(|id| !used.contains(id));
        if let Some(fid) = free {
            let filter = tl::types::DialogFilter {
                contacts: false,
                non_contacts: false,
                groups: false,
                broadcasts: false,
                bots: false,
                exclude_muted: false,
                exclude_read: false,
                exclude_archived: false,
                title_noanimate: false,
                id: fid,
                title: tl::types::TextWithEntities {
                    text: "ElysRust".to_string(),
                    entities: vec![],
                }.into(),
                emoticon: None,
                color: None,
                pinned_peers: vec![],
                include_peers: vec![forum_ref.into(), bot_ref.into()],
                exclude_peers: vec![],
            };
            let ok = state
                .client
                .invoke(&tl::functions::messages::UpdateDialogFilter {
                    id: fid,
                    filter: Some(filter.into()),
                })
                .await;
            if ok.is_ok() {
                folder_id = Some(fid as i64);
            }
        }
    }
    {
        let mut infra = state.infra.lock().unwrap();
        infra.bot_token = Some(bot_token);
        infra.bot_username = Some(bot_username.clone());
        infra.forum_channel_id = Some(forum_id);
        infra.backup_topic_id = topic_id;
        infra.folder_id = folder_id;
        infra.own = true;
    }
    save_infra(state);
    info!(bot = %bot_username, forum = forum_id, "own infrastructure created");
    Ok(format!(
        "Созданы: бот @{}, форум ElysRust (id {}), топик Backups ({}), папка ElysRust ({}). Бэкапы и инлайн-кнопки теперь через своего бота и свой форум.",
        bot_username,
        forum_id,
        topic_id.map(|t| t.to_string()).unwrap_or_else(|| "—".into()),
        folder_id.map(|f| f.to_string()).unwrap_or_else(|| "не создана".into())
    ))
}
fn parse_duration(s: &str) -> Option<u64> {
    let mut total: u64 = 0;
    let mut num = String::new();
    let mut any = false;
    for ch in s.chars() {
        if ch.is_ascii_digit() {
            num.push(ch);
        } else {
            let mult = match ch {
                'h' | 'H' | 'ч' | 'Ч' => 3600,
                'm' | 'M' | 'м' | 'М' => 60,
                's' | 'S' | 'с' | 'С' => 1,
                _ => return None,
            };
            if num.is_empty() {
                return None;
            }
            total += num.parse::<u64>().ok()? * mult;
            num.clear();
            any = true;
        }
    }
    if !num.is_empty() || !any {
        return None;
    }
    Some(total)
}
fn fmt_duration(mut secs: u64) -> String {
    let h = secs / 3600;
    secs %= 3600;
    let m = secs / 60;
    let s = secs % 60;
    let mut out = String::new();
    if h > 0 {
        out.push_str(&format!("{h}h"));
    }
    if m > 0 {
        out.push_str(&format!("{m}m"));
    }
    if s > 0 || out.is_empty() {
        out.push_str(&format!("{s}s"));
    }
    out
}
fn farm_delay(base: u64, rnd: Option<(char, u64)>) -> u64 {
    let d = match rnd {
        None => base as i64,
        Some(('-', r)) => base as i64 - rand_range(0, r as i64),
        Some(('+', r)) => base as i64 + rand_range(0, r as i64),
        Some((_, r)) => base as i64 + rand_range(-(r as i64), r as i64),
    };
    d.max(3) as u64
}
fn spawn_farm(state: &State, chat_id: i64, peer: PeerRef, word: String, base: u64, rnd: Option<(char, u64)>, first_next: i64) {
    if let Some(old) = state.farms.lock().unwrap().remove(&chat_id) {
        old.handle.abort();
    }
    let next_send = Arc::new(std::sync::atomic::AtomicI64::new(first_next));
    let task_state = state.clone();
    let task_next = next_send.clone();
    let w = word.clone();
    let handle = tokio::spawn(async move {
        let mut next = first_next;
        loop {
            let wait = next - now_unix();
            if wait > 0 {
                tokio::time::sleep(Duration::from_secs(wait as u64)).await;
            }
            if let Err(e) = task_state.client.send_message(peer, w.clone()).await {
                warn!("autofarm send failed, stopping farm in {chat_id}: {e}");
                break;
            }
            next = now_unix() + farm_delay(base, rnd) as i64;
            task_next.store(next, std::sync::atomic::Ordering::Relaxed);
            farm_save(&task_state);
            info!("autofarm sent in chat {chat_id}, next in {}s", next - now_unix());
        }
    });
    state.farms.lock().unwrap().insert(chat_id, FarmTask { handle, word, base, rnd, next_send });
}
fn farm_save(state: &State) {
    let mut obj = serde_json::Map::new();
    for (chat, f) in state.farms.lock().unwrap().iter() {
        obj.insert(
            chat.to_string(),
            serde_json::json!({"word": f.word, "base": f.base,
                "rnd_sign": f.rnd.map(|(c, _)| c.to_string()),
                "rnd_secs": f.rnd.map(|(_, r)| r),
                "next_send": f.next_send.load(std::sync::atomic::Ordering::Relaxed)}),
        );
    }
    db_set(state, "autofarm", "farms", serde_json::Value::Object(obj));
}
async fn resume_farms(state: &State) {
    let Some(farms) = db_get(state, "autofarm", "farms") else { return };
    let Some(obj) = farms.as_object() else { return };
    let entries: Vec<(i64, String, u64, Option<(char, u64)>, Option<i64>)> = obj
        .iter()
        .filter_map(|(chat, v)| {
            let chat: i64 = chat.parse().ok()?;
            let word = v.get("word")?.as_str()?.to_string();
            let base = v.get("base")?.as_u64()?;
            let rnd = match (v.get("rnd_sign").and_then(|x| x.as_str()), v.get("rnd_secs").and_then(|x| x.as_u64())) {
                (Some(s), Some(r)) => Some((s.chars().next().unwrap_or('±'), r)),
                _ => None,
            };
            Some((chat, word, base, rnd, v.get("next_send").and_then(|x| x.as_i64())))
        })
        .collect();
    for (chat, word, base, rnd, next_send) in entries {
        if let Some(peer_id) = PeerId::from_bot_api_dialog_id(chat) {
            let peer = resolve_peer_ref(state, peer_id, None).await;
            let first_next = next_send.unwrap_or_else(|| now_unix() + farm_delay(base, rnd) as i64);
            info!("autofarm resumed in chat {chat}, next send in {}s", (first_next - now_unix()).max(0));
            spawn_farm(state, chat, peer, word, base, rnd, first_next);
            farm_save(state);
        }
    }
}
async fn cmd_autofarm(state: &State, msg: &grammers_client::update::Message, args: &str) {
    let chat_id = msg.peer_id().bot_api_dialog_id().unwrap_or(0);
    let parts: Vec<&str> = args.split_whitespace().collect();
    match parts.first().map(|s| s.to_lowercase()).as_deref() {
        Some("off") => {
            let removed = state.farms.lock().unwrap().remove(&chat_id);
            if let Some(f) = removed {
                f.handle.abort();
                farm_save(state);
                edit_html(state, msg, "⏹ <b>Автофарм выключен.</b>".into()).await;
            } else {
                edit_html(state, msg, "⏹ <b>Автофарм в этом чате не запущен.</b>".into()).await;
            }
        }
        Some("status") => {
            let farm_info = state
                .farms
                .lock()
                .unwrap()
                .get(&chat_id)
                .map(|f| (f.word.clone(), f.base, f.rnd, f.next_send.load(std::sync::atomic::Ordering::Relaxed)));
            if let Some((word, base, rnd, next_send)) = farm_info {
                let rnd = match rnd {
                    Some((c, r)) => format!("{c}{}", fmt_duration(r)),
                    None => "off".into(),
                };
                let left = next_send - now_unix();
                let next_text = if left > 0 { format!("через {}", fmt_duration(left as u64)) } else { "сейчас".to_string() };
                let text = format!(
                    "✅ <b>Автофарм работает:</b> <code>{}</code> каждые {}, random: {}\n⏰ <b>Следующая отправка:</b> {}",
                    esc(&word),
                    fmt_duration(base),
                    rnd,
                    next_text
                );
                edit_html(state, msg, text).await;
            } else {
                edit_html(state, msg, "⏹ <b>Автофарм в этом чате не запущен.</b>".into()).await;
            }
        }
        Some("on") => {

            if parts.len() < 5 || parts[3] != "random" {
                edit_html(state, msg, "❌ <b>Формат:</b> <code>.autofarm on слово 5m random off</code> или <code>.autofarm on слово 5m random on +-1m</code>".into()).await;
                return;
            }
            let word = parts[1].to_string();
            let Some(base) = parse_duration(parts[2]) else {
                edit_html(state, msg, "❌ <b>Не понял время, пример:</b> <code>1h5m3s</code>".into()).await;
                return;
            };
            if base < 3 {
                edit_html(state, msg, "❌ <b>Минимальный интервал — 3 секунды</b> (в оригинале был 1с, поднял ради антифлуда).".into()).await;
                return;
            }
            let rnd = match parts[4] {
                "off" => None,
                "on" => {
                    let Some(spec) = parts.get(5) else {
                        edit_html(state, msg, "❌ <b>Укажи рандом, пример:</b> <code>random on +-1m</code>".into()).await;
                        return;
                    };
                    let (sign, rest) = if let Some(r) = spec.strip_prefix("+-").or_else(|| spec.strip_prefix("-+")) {
                        ('±', r)
                    } else if let Some(r) = spec.strip_prefix('+') {
                        ('+', r)
                    } else if let Some(r) = spec.strip_prefix('-') {
                        ('-', r)
                    } else if let Some(r) = spec.strip_prefix('±') {
                        ('±', r)
                    } else {
                        ('±', *spec)
                    };
                    match parse_duration(rest) {
                        Some(r) => Some((sign, r)),
                        None => {
                            edit_html(state, msg, "❌ <b>Не понял рандом-время.</b>".into()).await;
                            return;
                        }
                    }
                }
                _ => {
                    edit_html(state, msg, "❌ <b>random off или random on +-время</b>".into()).await;
                    return;
                }
            };
            let peer = resolve_peer_ref(state, msg.peer_id(), Some(msg)).await;
            spawn_farm(state, chat_id, peer, word.clone(), base, rnd, now_unix());
            farm_save(state);
            let rnd_text = match rnd {
                Some((c, r)) => format!("{c}{}", fmt_duration(r)),
                None => "off".into(),
            };
            edit_html(
                state,
                msg,
                format!(
                    "▶️ <b>Автофарм запущен:</b> <code>{}</code> каждые {}, random: {}",
                    esc(&word),
                    fmt_duration(base),
                    rnd_text
                ),
            )
            .await;
        }
        _ => {
            edit_html(state, msg, "<b>AutoFarm</b>\n<code>.autofarm on слово 5m random off</code>\n<code>.autofarm on слово 5m random on +-1m</code>\n<code>.autofarm off</code> · <code>.autofarm status</code>\nМинимум 3с, состояние в db, после рестарта включённый фарм продолжается.".into()).await;
        }
    }
}

async fn cmd_deleteallsms(state: &State, msg: &grammers_client::update::Message, args: &str) {
    let chat_id = msg.peer_id().bot_api_dialog_id().unwrap_or(0);
    if Some(chat_id) == state.self_bare_id {
        edit_html(state, msg, "⛔ <b>Избранное не трогаю</b>".into()).await;
        return;
    }
    if let Some(peer) = msg.peer() {
        use grammers_client::peer::Peer;
        match peer {
            Peer::User(u) if u.is_bot() => {
                edit_html(state, msg, "⛔ <b>В ботах не работаю</b>".into()).await;
                return;
            }
            Peer::Channel(_) => {
                edit_html(state, msg, "⛔ <b>В каналах не работаю</b>".into()).await;
                return;
            }
            _ => {}
        }
    }
    if args.trim().to_lowercase() != "confirm" {
        edit_html(state, msg, "⚠️ <b>Это удалит все твои сообщения и реакции в этом чате, для всех участников.</b>\nЗапусти: <code>.deleteallsms confirm</code>".into()).await;
        return;
    }
    let peer = resolve_peer_ref(state, msg.peer_id(), Some(msg)).await;
    let client = state.client.clone();
    let _ = client.delete_messages(peer, &[msg.id()]).await;

    let mut deleted = 0usize;
    let mut iter = client.iter_messages(peer);
    let mut batch: Vec<i32> = Vec::new();
    loop {
        match iter.next().await {
            Ok(Some(m)) => {
                if m.outgoing() {
                    batch.push(m.id());
                    if batch.len() >= 100 {
                        let b = std::mem::take(&mut batch);
                        deleted += b.len();
                        let _ = with_flood(|| {
                            let client = client.clone();
                            let b = b.clone();
                            async move { client.delete_messages(peer, &b).await }
                        })
                        .await;
                    }
                }
            }
            Ok(None) => break,
            Err(e) => {
                warn!("deleteallsms iter failed: {e}");
                break;
            }
        }
    }
    if !batch.is_empty() {
        deleted += batch.len();
        let _ = client.delete_messages(peer, &batch).await;
    }

    let mut removed_reactions = 0usize;
    let mut iter = client.iter_messages(peer).limit(3000);
    loop {
        match iter.next().await {
            Ok(Some(m)) => {
                let has_own = match &m.raw {
                    tl::enums::Message::Message(mm) => mm
                        .reactions
                        .as_ref()
                        .map(|r| match r {
                            tl::enums::MessageReactions::Reactions(rr) => {
                                rr.results.iter().any(|x| matches!(x, tl::enums::ReactionCount::Count(c) if c.chosen_order.is_some()))
                            }
                        })
                        .unwrap_or(false),
                    _ => false,
                };
                if has_own {
                    if client
                        .send_reactions(peer, m.id(), grammers_client::message::InputReactions::remove())
                        .await
                        .is_ok()
                    {
                        removed_reactions += 1;
                    }
                }
            }
            Ok(None) => break,
            Err(_) => break,
        }
    }
    let _ = client
        .send_message(
            peer,
            input_html(&format!(
                "✅ <b>Удалено моих сообщений:</b> <code>{deleted}</code>\n<b>Снято моих реакций:</b> <code>{removed_reactions}</code> (поиск по последним 3000 сообщениям чата)"
            )),
        )
        .await;
}

async fn cmd_stats(state: &State, msg: &grammers_client::update::Message) {
    edit_html(state, msg, format!("{} <b>Загрузка статистики...</b>", cem(5309893756244206277, "🫥"))).await;
    let stats_started = Instant::now();
    let mut partial = false;
    info!("stats: collecting blocked users");

    let (mut blocked_users, mut blocked_bots) = (0usize, 0usize);
    let mut offset = 0i32;
    loop {
        let req = tl::functions::contacts::GetBlocked { my_stories_from: false, offset, limit: 100 };
        match tokio::time::timeout(Duration::from_secs(15), state.client.invoke(&req)).await {
            Err(_) => { warn!("stats getBlocked timed out"); partial = true; break; }
            Ok(Err(e)) => { warn!("stats getBlocked failed: {e}"); partial = true; break; }
            Ok(Ok(res)) => {
                let users = match res {
                    tl::enums::contacts::Blocked::Blocked(b) => b.users,
                    tl::enums::contacts::Blocked::Slice(b) => b.users,
                };
                let n = users.len();
                for u in &users {
                    if let tl::enums::User::User(u) = u {
                        if u.bot {
                            blocked_bots += 1;
                        } else {
                            blocked_users += 1;
                        }
                    }
                }
                if n < 100 {
                    break;
                }
                offset += 100;
            }
        }
        if stats_started.elapsed() > Duration::from_secs(45) { partial = true; break; }
    }
    info!("stats: blocked done in {:?}, collecting dialogs", stats_started.elapsed());
    let (mut total, mut personal, mut bots, mut groups, mut channels, mut archived) =
        (0usize, 0usize, 0usize, 0usize, 0usize, 0usize);
    let mut iter = state.client.iter_dialogs();
    loop {
        if stats_started.elapsed() > Duration::from_secs(60) || total >= 5000 {
            warn!("stats: dialog scan stopped at {total} (deadline/cap)");
            partial = true;
            break;
        }
        match tokio::time::timeout(Duration::from_secs(15), iter.next()).await {
            Err(_) => { warn!("stats: iter_dialogs timed out at {total}"); partial = true; break; }
            Ok(Err(e)) => { warn!("stats dialogs failed: {e}"); partial = true; break; }
            Ok(Ok(next)) => match next {
            Some(dialog) => {
                state.peers.lock().unwrap().insert(dialog.peer_id(), dialog.peer_ref());
                if matches!(&dialog.raw, tl::enums::Dialog::Dialog(d) if d.folder_id == Some(1)) {
                    archived += 1;
                }
                use grammers_client::peer::Peer;
                match dialog.peer() {
                    Peer::User(u) => {
                        total += 1;
                        if u.is_bot() {
                            bots += 1;
                        } else {
                            personal += 1;
                        }
                    }
                    Peer::Group(_) | Peer::Community(_) => {
                        total += 1;
                        groups += 1;
                    }
                    Peer::Channel(_) => {
                        total += 1;
                        channels += 1;
                    }
                }
            }
            None => break,
            }
        }
    }
    info!("stats: done total={total} in {:?}", stats_started.elapsed());
    let out = format!(
        "{} <b>Статистика аккаунта</b>\n{} <b>Всего чатов:</b> <code>{total}</code>\n{} <b>Личных:</b> <code>{personal}</code>\n{} <b>Ботов:</b> <code>{bots}</code>\n{} <b>Групп:</b> <code>{groups}</code>\n{} <b>Каналов:</b> <code>{channels}</code>\n{} <b>Архивированных:</b> <code>{archived}</code>\n{} <b>Всего заблокированных:</b> <code>{}</code>\nͰ {} <b>Пользователи:</b> <code>{blocked_users}</code>\nͰ {} <b>Боты:</b> <code>{blocked_bots}</code>",
        cem(5774022692642492953, "✅"),
        cem(5208454037531280484, "💜"),
        cem(6035084557378654059, "👤"),
        cem(6030400221232501136, "🤖"),
        cem(6032609071373226027, "👥"),
        cem(5870886806601338791, "👥"),
        cem(5870563425628721113, "📨"),
        cem(5870948572526022116, "✋"),
        blocked_users + blocked_bots,
        cem(6035084557378654059, "👤"),
        cem(6030400221232501136, "🤖"),
    );
    let out = if partial {
        format!("{out}\n⚠️ <b>Частичная статистика:</b> сбор прерван по таймауту/лимиту, цифры могут быть неполными")
    } else { out };
    edit_html(state, msg, out).await;
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}
fn zip_stored(files: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    let mut central: Vec<u8> = Vec::new();
    for (name, data) in files {
        let offset = out.len() as u32;
        let crc = crc32(data);
        let nb = name.as_bytes();
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0x0800u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0x21u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(nb);
        out.extend_from_slice(data);
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0x0800u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0x21u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        central.extend_from_slice(&[0u8; 12]);
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(nb);
    }
    let cd_offset = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0u8; 4]);
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}
fn date_stamp() -> String {

    let secs = now_unix();
    let days = secs.div_euclid(86400);
    let tod = secs.rem_euclid(86400);
    let (y, m, d) = {
        let z = days + 719468;
        let era = z.div_euclid(146097);
        let doe = z.rem_euclid(146097);
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        (if m <= 2 { y + 1 } else { y }, m, d)
    };
    format!("{d:02}-{m:02}-{y}-{:02}-{:02}", tod / 3600, (tod % 3600) / 60)
}
fn bot_api_send_document(token: &str, chat_id: i64, topic: Option<i64>, filename: &str, data: &[u8], caption: &str) -> Result<i64, String> {
    let boundary = "----elysrustboundary7MA4YWxkTrZu0gW";
    let mut body: Vec<u8> = Vec::new();
    let mut field = |body: &mut Vec<u8>, name: &str, value: &str| {
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes());
    };
    field(&mut body, "chat_id", &chat_id.to_string());
    if let Some(t) = topic {
        field(&mut body, "message_thread_id", &t.to_string());
    }
    if !caption.is_empty() {
        field(&mut body, "caption", caption);
    }
    body.extend_from_slice(
        format!("--{boundary}\r\nContent-Disposition: form-data; name=\"document\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n").as_bytes(),
    );
    body.extend_from_slice(data);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let resp = ureq::post(&format!("https://api.telegram.org/bot{token}/sendDocument"))
        .timeout(Duration::from_secs(60))
        .set("Content-Type", &format!("multipart/form-data; boundary={boundary}"))
        .send_bytes(&body)
        .map_err(|e| e.to_string())?;
    let v: serde_json::Value = resp.into_json().map_err(|e| e.to_string())?;
    v.pointer("/result/message_id")
        .and_then(|x| x.as_i64())
        .ok_or_else(|| "bot api: no message_id in response".to_string())
}
fn backup_payload(state: &State, kind: &str) -> (String, Vec<u8>) {
    let stamp = date_stamp();
    let db_bytes = std::fs::read(&state.db_path).unwrap_or_else(|_| b"{}".to_vec());
    let mut mod_files: Vec<(String, Vec<u8>)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&state.cfg.modules_dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().map(|x| x == "lua").unwrap_or(false) {
                if let (Some(name), Ok(data)) = (p.file_name().and_then(|n| n.to_str()), std::fs::read(&p)) {
                    mod_files.push((name.to_string(), data));
                }
            }
        }
    }
    mod_files.push(("db_mods.json".into(), b"{}".to_vec()));
    let mods_zip = zip_stored(&mod_files);
    match kind {
        "db" => (format!("db-backup-{stamp}.json"), db_bytes),
        "mods" => (format!("mods-{stamp}.zip"), mods_zip),
        _ => (
            format!("elys-{stamp}.backup"),
            zip_stored(&[("db.json".into(), db_bytes), ("mods.zip".into(), mods_zip)]),
        ),
    }
}
async fn do_backup(state: &State, kind: &str) -> Result<String, String> {
    let infra = infra_of(state);
    let token = infra.bot_token.clone().ok_or("бот не настроен: выполни .setup")?;
    let channel = infra.forum_channel_id.ok_or("форум не настроен: выполни .setup")?;
    let (filename, data) = backup_payload(state, kind);
    let chat_id = -1000000000000i64 - channel;
    let topic = infra.backup_topic_id;
    let caption = "💾 ElysRust backup. Внутри db.json (настройки и ключи модулей) и модули — не передавай никому.";
    let mid = tokio::task::spawn_blocking(move || {
        bot_api_send_document(&token, chat_id, topic, &filename, &data, caption)
    })
    .await
    .map_err(|e| e.to_string())??;
    db_set(state, "backup", "last_backup", serde_json::json!(now_unix()));
    Ok(match topic {
        Some(t) => format!("https://t.me/c/{channel}/{t}/{mid}"),
        None => format!("https://t.me/c/{channel}/{mid}"),
    })
}
fn spawn_backup_loop(state: &State) {
    if state.cfg.bot_token.is_none() || state.cfg.forum_channel_id.is_none() {
        return;
    }

    let db_path = state.db_path.clone();
    let modules_dir = state.cfg.modules_dir.clone();
    let token = state.cfg.bot_token.clone().unwrap();
    let channel = state.cfg.forum_channel_id.unwrap();
    let topic = state.cfg.backup_topic_id;
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            let root: serde_json::Value = std::fs::read_to_string(&db_path)
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_else(|| serde_json::json!({}));
            let infra = infra_of(&state);
            let (Some(token), Some(channel)) = (infra.bot_token.clone(), infra.forum_channel_id) else {
                continue;
            };
            let topic = infra.backup_topic_id;
            let period = root.pointer("/backup/period").and_then(|v| v.as_i64()).unwrap_or(0);
            if period <= 0 {
                continue;
            }
            let last = root.pointer("/backup/last_backup").and_then(|v| v.as_i64()).unwrap_or(0);
            if now_unix() - last < period {
                continue;
            }
            let db_bytes = std::fs::read(&db_path).unwrap_or_else(|_| b"{}".to_vec());
            let mut mod_files: Vec<(String, Vec<u8>)> = Vec::new();
            if let Ok(rd) = std::fs::read_dir(&modules_dir) {
                for e in rd.flatten() {
                    let p = e.path();
                    if p.extension().map(|x| x == "lua").unwrap_or(false) {
                        if let (Some(name), Ok(data)) = (p.file_name().and_then(|n| n.to_str()), std::fs::read(&p)) {
                            mod_files.push((name.to_string(), data));
                        }
                    }
                }
            }
            mod_files.push(("db_mods.json".into(), b"{}".to_vec()));
            let payload = zip_stored(&[("db.json".into(), db_bytes), ("mods.zip".into(), zip_stored(&mod_files))]);
            let filename = format!("backup-{}.backup", date_stamp());
            let token2 = token.clone();
            let res = tokio::task::spawn_blocking(move || {
                bot_api_send_document(&token2, -1000000000000i64 - channel, topic, &filename, &payload, "")
            })
            .await;
            match res {
                Ok(Ok(_)) => {
                    info!("auto backup sent");
                    let mut root = root;
                    if let Some(o) = root.as_object_mut() {
                        let e = o.entry("backup".to_string()).or_insert_with(|| serde_json::json!({}));
                        if let Some(eo) = e.as_object_mut() {
                            eo.insert("last_backup".into(), serde_json::json!(now_unix()));
                        }
                    }
                    let tmp = db_path.with_extension("json.tmp");
                    if std::fs::write(&tmp, serde_json::to_string_pretty(&root).unwrap_or_default()).is_ok() {
                        let _ = std::fs::rename(&tmp, &db_path);
                    }
                }
                _ => warn!("auto backup failed"),
            }
        }
    });
}

fn spawn_helper_bot(state: &State) {
    let state = state.clone();
    tokio::spawn(async move {
        let mut offset: i64 = 0;
        let mut current_token = String::new();
        loop {
            let Some(token) = infra_of(&state).bot_token else {
                tokio::time::sleep(Duration::from_secs(10)).await;
                continue;
            };
            if token != current_token {
                current_token = token.clone();
                offset = 0;
                info!("helper bot polling started");
            }
            let token2 = token.clone();
            let res = tokio::task::spawn_blocking(move || {
                let url = format!(
                    "https://api.telegram.org/bot{token2}/getUpdates?timeout=25&offset={offset}&allowed_updates=%5B%22message%22%2C%22callback_query%22%2C%22inline_query%22%5D"
                );
                ureq::get(&url)
                    .timeout(Duration::from_secs(35))
                    .call()
                    .ok()?
                    .into_json::<serde_json::Value>()
                    .ok()
            })
            .await
            .ok()
            .flatten();
            let Some(v) = res else {
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            };
            let Some(updates) = v.get("result").and_then(|r| r.as_array()) else {
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            };
            for upd in updates {
                if let Some(id) = upd.get("update_id").and_then(|x| x.as_i64()) {
                    offset = id + 1;
                }
                let state2 = state.clone();
                let token3 = token.clone();
                let upd = upd.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    helper_bot_handle(&state2, &token3, &upd)
                })
                .await;
            }
        }
    });
}
fn bot_api_post(token: &str, method: &str, body: serde_json::Value) {
    let _ = ureq::post(&format!("https://api.telegram.org/bot{token}/{method}"))
        .timeout(Duration::from_secs(15))
        .send_json(body);
}
fn helper_menu() -> serde_json::Value {
    serde_json::json!({"inline_keyboard": [
        [{"text": "📊 Статус", "callback_data": "elys/status"}, {"text": "🧩 Модули", "callback_data": "elys/modules"}],
        [{"text": "💾 Бэкап сейчас", "callback_data": "elys/backup"}, {"text": "🔄 Перезапуск", "callback_data": "elys/restart"}],
        [{"text": "❓ Помощь", "callback_data": "elys/help"}]
    ]})
}
fn helper_status_text(state: &State) -> String {
    let infra = infra_of(state);
    format!(
        "📊 ElysRust {VERSION}\nRAM: {:.1} MB\nUptime: {}\nМодулей Lua: {}\nБот: @{}\nФорум бэкапов: {}\nАвто-бэкап: {}",
        rss_mb(),
        fmt_uptime_hms(state.started.elapsed()),
        state.module_names().len(),
        infra.bot_username.clone().unwrap_or_else(|| "legacy".into()),
        infra.forum_channel_id.map(|f| f.to_string()).unwrap_or_else(|| "не настроен".into()),
        match db_get(state, "backup", "period").and_then(|v| v.as_i64()) {
            Some(p) if p > 0 => format!("каждые {} ч", p / 3600),
            _ => "выключен".to_string(),
        }
    )
}
fn helper_bot_handle(state: &State, token: &str, upd: &serde_json::Value) {
    let owner = state.cfg.owner_id.or(state.self_bare_id).unwrap_or(0);
    if let Some(m) = upd.get("message") {
        let from = m.pointer("/from/id").and_then(|x| x.as_i64()).unwrap_or(0);
        let chat = m.pointer("/chat/id").and_then(|x| x.as_i64()).unwrap_or(0);
        let text = m.get("text").and_then(|x| x.as_str()).unwrap_or("");
        if from != owner {
            if text.starts_with("/start") {
                bot_api_post(token, "sendMessage", serde_json::json!({
                    "chat_id": chat,
                    "text": "Привет! Я бот-помощник ElysRust. Управление юзерботом доступно только владельцу."
                }));
            }
            return;
        }
        match text.split_whitespace().next().unwrap_or("") {
            "/start" | "/help" | "/menu" => {
                bot_api_post(token, "sendMessage", serde_json::json!({
                    "chat_id": chat,
                    "text": "⚡️ ElysRust helper\nУправление юзерботом кнопками ниже. Команды в чатах пишутся с префиксом . : .ping .info .help .modules .autofarm .stats .backupall .settings",
                    "reply_markup": helper_menu()
                }));
            }
            "/profile" | "/status" => {
                bot_api_post(token, "sendMessage", serde_json::json!({
                    "chat_id": chat, "text": helper_status_text(state), "reply_markup": helper_menu()
                }));
            }
            _ => {}
        }
    } else if let Some(cq) = upd.get("callback_query") {
        let from = cq.pointer("/from/id").and_then(|x| x.as_i64()).unwrap_or(0);
        let id = cq.get("id").and_then(|x| x.as_str()).unwrap_or("");
        let chat = cq.pointer("/message/chat/id").and_then(|x| x.as_i64()).unwrap_or(0);
        if from != owner {
            bot_api_post(token, "answerCallbackQuery", serde_json::json!({
                "callback_query_id": id, "text": "Только для владельца", "show_alert": true
            }));
            return;
        }
        bot_api_post(token, "answerCallbackQuery", serde_json::json!({"callback_query_id": id}));
        let data = cq.get("data").and_then(|x| x.as_str()).unwrap_or("");
        let text = match data {
            "elys/status" | "elys/profile" => helper_status_text(state),
            "elys/modules" => {
                let mut out = String::from("🧩 Вшитые модули:\n");
                for (name, cmds) in BUILTIN_MODULES {
                    out.push_str(&format!("• {name}: {cmds}\n"));
                }
                let lua = state.module_names();
                out.push_str(&format!("Lua-модули: {}", if lua.is_empty() { "нет".into() } else { lua.join(", ") }));
                out
            }
            "elys/backup" => {
                let infra = infra_of(state);
                match (infra.bot_token.clone(), infra.forum_channel_id) {
                    (Some(tok), Some(channel)) => {
                        let (filename, payload) = backup_payload(state, "all");
                        match bot_api_send_document(&tok, -1000000000000i64 - channel, infra.backup_topic_id, &filename, &payload, "💾 ElysRust backup (вручную из меню бота)") {
                            Ok(mid) => {
                                db_set(state, "backup", "last_backup", serde_json::json!(now_unix()));
                                format!("✅ Бэкап отправлен в форум: https://t.me/c/{}/{}", channel, mid)
                            }
                            Err(e) => format!("❌ Бэкап не удался: {e}"),
                        }
                    }
                    _ => "❌ Форум не настроен: выполни .setup в юзерботе".to_string(),
                }
            }
            "elys/restart" => {
                let args: Vec<String> = state.args.iter().skip(1).cloned().collect();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(2));
                    if let Ok(exe) = std::env::current_exe() {
                        use std::os::unix::process::CommandExt;
                        let _ = std::process::Command::new(&exe).args(&args).exec();
                    }
                });
                "🔄 Перезапуск ElysRust...".to_string()
            }
            _ => "⚡️ Команды: .ping .info .help .modules .dlm .autofarm .stats .backupall .settings .setup".to_string(),
        };
        bot_api_post(token, "sendMessage", serde_json::json!({
            "chat_id": chat, "text": text, "reply_markup": helper_menu()
        }));
    } else if let Some(iq) = upd.get("inline_query") {
        let from = iq.pointer("/from/id").and_then(|x| x.as_i64()).unwrap_or(0);
        let id = iq.get("id").and_then(|x| x.as_str()).unwrap_or("");
        if from != owner {
            bot_api_post(token, "answerInlineQuery", serde_json::json!({
                "inline_query_id": id, "results": [], "cache_time": 0, "is_personal": true
            }));
            return;
        }
        bot_api_post(token, "answerInlineQuery", serde_json::json!({
            "inline_query_id": id, "cache_time": 0, "is_personal": true,
            "results": [
                {
                    "type": "article", "id": "status", "title": "ElysRust статус",
                    "description": "RAM, uptime, модули",
                    "input_message_content": {"message_text": helper_status_text(state)},
                    "reply_markup": helper_menu()
                },
                {
                    "type": "article", "id": "help", "title": "ElysRust help",
                    "description": "Команды юзербота",
                    "input_message_content": {"message_text": "⚡️ ElysRust: .ping .info .help .modules .autofarm .stats .backupall .settings"},
                    "reply_markup": helper_menu()
                }
            ]
        }));
    }
}
