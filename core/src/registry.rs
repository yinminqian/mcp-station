//! 注册表：配置、正在运行的上游、客户端会话、内存采样，都在这里。网关（northbound / router）和控制接口（control）只通过它读写。
//!
//! 生命周期规则（docs/ARCHITECTURE.md §1）：一个 MCP 被默认服务或任一命名服务用到才运行。配置一变就 `reconcile`：
//! 多出来的停掉、新用到的启动、定义（或全局环境变量）变了的重启——这是 mcp-rust catalog 的 reload 语义。
//!
//! 和 mcp-rust 的 registry 不同：那里是全局的"slug__工具名"表加 glob 规则，表达不了"单个 MCP 的地址不加前缀"和别名前缀，
//! 所以路由改成按地址（Route）算成员，每个成员带自己的前缀。

use crate::calls::Calls;
use crate::config::{self, ConfigFile, McpEntry};
use crate::events::{Event, Events};
use crate::jsonrpc::{Id, Message};
use crate::upstream::{self, Catalog, Inbound, State, UpstreamHandle};
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// 客户端连的是哪个地址。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "name", rename_all = "lowercase")]
pub enum Route {
    /// `/mcp`：所有开关打开的 MCP，工具名加 `<名字>__` 前缀。
    Default,
    /// `/s/<服务>/mcp`：自己挑的几个 MCP，也加前缀。
    Named(String),
    /// `/servers/<名字>/mcp`：只有它自己，不加前缀（和单独连这个 MCP 一模一样）。
    Single(String),
}

impl Route {
    pub fn kind(&self) -> &'static str {
        match self {
            Route::Default => "default",
            Route::Named(_) => "named",
            Route::Single(_) => "single",
        }
    }
    pub fn service(&self) -> Option<&str> {
        match self {
            Route::Named(n) => Some(n),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Member {
    pub name: String,
    pub prefix: String,
}

/// 客户端会话。只放在内存里：客户端名编在会话 id 里（见 northbound 的 `new_session_id`），内核重启后从 id 解回来，不用写盘。
#[derive(Clone, Debug)]
pub struct SessionInfo {
    pub client: String,
    pub route: Route,
    /// 最近一次带这个会话 id 的请求时间（Unix 秒）。
    pub last_seen: f64,
}

/// 会话空闲多久算断开：从会话表里移除，也不再计入"N 个连接"。移除不丢东西——客户端再来请求会被接管，名字从 id 解回来。
pub const SESSION_IDLE: Duration = Duration::from_secs(24 * 3600);
/// 会话数的保险丝，防某个客户端死循环 initialize。超了按最近活动淘汰到九成。
const MAX_SESSIONS: usize = 5000;

/// 旧版内核写的 sessions.json 里的一条，只取名字（新内核不再写这个文件）。
#[derive(Deserialize)]
struct LegacySession {
    client: String,
}

struct Up {
    fingerprint: String,
    handle: UpstreamHandle,
    stop: CancellationToken,
}

pub struct Gateway {
    pub port: u16,
    /// 网关端口起不来的原因（被别的程序占着之类）。这时控制接口照常可用，界面能显示原因、能改端口。
    pub error: Option<String>,
}

/// 一个还在跑的客户端请求：在哪个 MCP 上、发给它的 id 是什么（网关自己编的，全局唯一）。取消时用。
pub struct Inflight {
    pub mcp: String,
    pub id: Id,
}

/// 一个等着收进度的请求：客户端原来的 token，和往它的响应流里推消息的通道。
pub struct ProgressSink {
    pub token: Value,
    pub tx: tokio::sync::mpsc::UnboundedSender<Message>,
}

pub struct Registry {
    /// （会话 id，客户端请求 id）→ 正在跑的请求。客户端的 id 在不同会话里会撞，所以带上会话。
    pub inflight: DashMap<(String, String), Inflight>,
    /// 网关自己的 progressToken → 客户端的。不同会话的 token 会撞，所以发给上游前换成网关的。
    pub progress: DashMap<String, ProgressSink>,
    next_uid: std::sync::atomic::AtomicU64,
    cfg: RwLock<ConfigFile>,
    config_error: RwLock<Option<String>>,
    ups: RwLock<BTreeMap<String, Up>>,
    pub sessions: DashMap<String, SessionInfo>,
    /// 旧版 sessions.json 里的 会话 id → 客户端名。升级后过渡用：旧内核开的会话被接管时还认得名字，文件过期后清空。
    legacy_clients: Mutex<HashMap<String, String>>,
    pub events: Events,
    pub calls: Calls,
    pub gateway: Mutex<Gateway>,
    port_tx: tokio::sync::watch::Sender<u16>,
    memory: Mutex<(Option<u64>, HashMap<String, u64>)>,
    login_path: Option<String>,
    shutdown: CancellationToken,
    pub started_at: f64,
}

impl Registry {
    pub fn new(loaded: config::Loaded, login_path: Option<String>, shutdown: CancellationToken) -> (Arc<Self>, tokio::sync::watch::Receiver<u16>) {
        let port = loaded.cfg.port;
        let (port_tx, port_rx) = tokio::sync::watch::channel(port);
        let reg = Arc::new(Self {
            inflight: DashMap::new(),
            progress: DashMap::new(),
            next_uid: std::sync::atomic::AtomicU64::new(1),
            cfg: RwLock::new(loaded.cfg),
            config_error: RwLock::new(loaded.error),
            ups: RwLock::new(BTreeMap::new()),
            sessions: DashMap::new(),
            legacy_clients: Mutex::new(load_legacy_sessions()),
            events: Events::new(),
            calls: Calls::load(),
            gateway: Mutex::new(Gateway { port, error: None }),
            port_tx,
            memory: Mutex::new((None, HashMap::new())),
            login_path,
            shutdown,
            started_at: upstream::now(),
        });
        (reg, port_rx)
    }

    pub fn config(&self) -> ConfigFile {
        self.cfg.read().unwrap().clone()
    }

    pub fn config_error(&self) -> Option<String> {
        self.config_error.read().unwrap().clone()
    }

    pub fn handle(&self, name: &str) -> Option<UpstreamHandle> {
        self.ups.read().unwrap().get(name).map(|u| u.handle.clone())
    }

    // ── 生命周期 ────────────────────────────────────────────────

    /// 按配置启停上游（见模块说明）。
    pub fn reconcile(self: &Arc<Self>) {
        let cfg = self.config();
        let global = serde_json::to_string(&cfg.env).unwrap_or_default();
        let desired: BTreeMap<String, (McpEntry, String)> = cfg
            .mcps
            .keys()
            .filter(|n| cfg.is_referenced(n))
            .filter_map(|n| {
                let e = cfg.entry(n)?.ok()?;
                let fp = format!("{}{}", serde_json::to_string(&e).unwrap_or_default(), global);
                Some((n.clone(), (e, fp)))
            })
            .collect();

        let mut ups = self.ups.write().unwrap();
        let stale: Vec<String> = ups
            .iter()
            .filter(|(n, u)| desired.get(*n).is_none_or(|(_, fp)| *fp != u.fingerprint))
            .map(|(n, _)| n.clone())
            .collect();
        for n in stale {
            if let Some(u) = ups.remove(&n) {
                tracing::info!(mcp = %n, "停止");
                u.stop.cancel();
            }
            self.events.emit(Event::Mcp(n));
        }
        for (n, (entry, fp)) in desired {
            if ups.contains_key(&n) {
                continue;
            }
            tracing::info!(mcp = %n, "启动");
            let stop = self.shutdown.child_token();
            let spec = upstream::Spec { name: Arc::from(n.as_str()), entry, global_env: cfg.env.clone(), login_path: self.login_path.clone() };
            let handle = upstream::spawn(spec, self.events.clone(), stop.clone());
            self.watch(&handle, stop.clone());
            ups.insert(n.clone(), Up { fingerprint: fp, handle, stop });
            self.events.emit(Event::Mcp(n));
        }
    }

    pub fn next_uid(&self) -> u64 {
        self.next_uid.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    /// 上游发来的通知：清单变了（list_changed）就重新拉一遍；进度（notifications/progress）按 token 推回发起请求的客户端。
    fn watch(self: &Arc<Self>, h: &UpstreamHandle, stop: CancellationToken) {
        let mut rx = h.subscribe();
        let h = h.clone();
        let reg = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop.cancelled() => return,
                    m = rx.recv() => match m {
                        Ok(Inbound::Notification(mut m)) if m.method_str() == "notifications/progress" => {
                            let Some(reg) = reg.upgrade() else { return };
                            let token = m.params.as_ref().and_then(|p| p.get("progressToken")).and_then(Value::as_str).map(str::to_string);
                            let sink = token.and_then(|t| reg.progress.get(&t).map(|s| (s.token.clone(), s.tx.clone())));
                            if let Some((original, tx)) = sink {
                                if let Some(p) = m.params.as_mut() {
                                    p["progressToken"] = original;
                                }
                                let _ = tx.send(m);
                            }
                        }
                        Ok(Inbound::Notification(m)) if m.method_str().ends_with("list_changed") => {
                            tracing::info!(mcp = %h.name, method = %m.method_str(), "上游清单变了，重新拉取");
                            if let Some(c) = refetch(&h).await {
                                h.shared.set_catalog(c);
                            }
                        }
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(_) => return,
                    }
                }
            }
        });
    }

    // ── 路由 ──────────────────────────────────────────────────

    /// 这个地址有哪些成员。None 表示地址不存在（404）。
    pub fn members(&self, route: &Route) -> Option<Vec<Member>> {
        let cfg = self.cfg.read().unwrap();
        let prefixed = |n: &String| {
            let alias = cfg.entry(n).and_then(Result::ok).and_then(|e| e.x.and_then(|x| x.alias)).unwrap_or_else(|| n.clone());
            Member { name: n.clone(), prefix: format!("{alias}__") }
        };
        match route {
            Route::Default => Some(cfg.mcps.keys().filter(|n| cfg.entry(n).and_then(Result::ok).is_some_and(|e| e.is_default())).map(prefixed).collect()),
            Route::Named(s) => Some(cfg.services.get(s)?.mcps.iter().filter(|n| cfg.mcps.contains_key(*n)).map(prefixed).collect()),
            Route::Single(n) => cfg.mcps.contains_key(n).then(|| vec![Member { name: n.clone(), prefix: String::new() }]),
        }
    }

    /// 带前缀的名字（工具 / prompt）属于哪个成员，原名是什么。前缀最长的先匹配，免得 `a__` 抢了 `a_b__` 的。
    pub fn resolve(members: &[Member], exposed: &str) -> Option<(Member, String)> {
        let mut m: Vec<&Member> = members.iter().collect();
        m.sort_by_key(|x| std::cmp::Reverse(x.prefix.len()));
        m.into_iter().find(|x| exposed.starts_with(&x.prefix)).map(|x| (x.clone(), exposed[x.prefix.len()..].to_string()))
    }

    /// 等成员都启动完（没有"启动中"的），最多等 `max`。内核刚重启时客户端立刻来要清单，等一下给完整的，而不是空的。
    pub async fn wait_settled(&self, members: &[Member], max: Duration) {
        let deadline = Instant::now() + max;
        while Instant::now() < deadline {
            let starting = members.iter().any(|m| self.handle(&m.name).is_some_and(|h| h.shared.state() == State::Starting));
            if !starting {
                return;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    pub fn catalog(&self, name: &str) -> Option<(Catalog, upstream::Status)> {
        let h = self.handle(name)?;
        let st = h.status();
        Some((st.catalog.clone(), st))
    }

    // ── 会话 ──────────────────────────────────────────────────

    pub fn session_open(&self, id: String, info: SessionInfo) {
        self.sessions.insert(id, info);
        // len() 要在 insert 的分片锁放掉之后调，不然同一分片会死锁
        if self.sessions.len() > MAX_SESSIONS {
            self.prune_sessions();
        }
        self.sessions_changed();
    }

    pub fn session_close(&self, id: &str) {
        if self.sessions.remove(id).is_some() {
            self.sessions_changed();
        }
    }

    /// 已知会话：记下这次活动，返回客户端名。不认识返回 None（由调用方接管）。只动内存。
    pub fn session_touch(&self, id: &str) -> Option<String> {
        let mut s = self.sessions.get_mut(id)?;
        s.last_seen = upstream::now();
        Some(s.client.clone())
    }

    /// 旧版内核开的会话叫什么（只在升级后的过渡期有）。
    pub fn legacy_client(&self, id: &str) -> Option<String> {
        self.legacy_clients.lock().unwrap().get(id).cloned()
    }

    /// 移除空闲超过 SESSION_IDLE 的会话；还超上限就按最近活动淘汰到九成。每小时一次，加上开会话时超上限。
    pub fn prune_sessions(&self) {
        let before = self.sessions.len();
        let cutoff = upstream::now() - SESSION_IDLE.as_secs_f64();
        self.sessions.retain(|_, s| s.last_seen >= cutoff);
        if self.sessions.len() > MAX_SESSIONS {
            let mut seen: Vec<(f64, String)> = self.sessions.iter().map(|e| (e.value().last_seen, e.key().clone())).collect();
            seen.sort_by(|a, b| a.0.total_cmp(&b.0));
            let excess = seen.len() - MAX_SESSIONS * 9 / 10;
            for (_, id) in seen.into_iter().take(excess) {
                self.sessions.remove(&id);
            }
        }
        if self.sessions.len() != before {
            self.sessions_changed();
        }
    }

    /// 旧版 sessions.json 过了过渡期（logfile::KEEP）就删掉，名字表一起清空。
    pub fn drop_legacy_sessions_if_old(&self) {
        if legacy_sessions_expired() {
            let _ = std::fs::remove_file(crate::paths::sessions());
            self.legacy_clients.lock().unwrap().clear();
        }
    }

    fn sessions_changed(&self) {
        self.events.emit(Event::Core);
        self.events.emit(Event::Services);
    }

    fn sessions_on(&self, f: impl Fn(&Route) -> bool) -> usize {
        let cutoff = upstream::now() - SESSION_IDLE.as_secs_f64();
        self.sessions.iter().filter(|e| e.value().last_seen >= cutoff && f(&e.value().route)).count()
    }

    // ── 给控制接口的 JSON ─────────────────────────────────────

    pub fn core_json(&self) -> Value {
        let g = self.gateway.lock().unwrap();
        json!({
            "version": crate::VERSION,
            "api": crate::control::API_VERSION,
            "pid": std::process::id(),
            "port": g.port,
            "startedAt": self.started_at,
            "gatewayError": g.error,
            "configError": self.config_error(),
            "defaultSessions": self.sessions_on(|r| *r == Route::Default),
            "memory": self.memory.lock().unwrap().0,
        })
    }

    pub fn mcp_json(&self, name: &str) -> Option<Value> {
        let cfg = self.cfg.read().unwrap();
        let raw = cfg.mcps.get(name)?.clone();
        let parsed = cfg.entry(name)?;
        let default = parsed.as_ref().map(|e| e.is_default()).unwrap_or(true);
        drop(cfg);
        let mem = self.memory.lock().unwrap().1.get(name).copied();
        let base = json!({ "name": name, "entry": raw, "default": default });
        let Some(h) = self.handle(name) else {
            let (state, error) = match parsed {
                Err(e) => ("config_error", Some(e)),
                Ok(_) => ("stopped", None),
            };
            return Some(merge(base, json!({ "state": state, "error": error, "tools": [], "resources": 0, "prompts": 0, "instructionsLength": 0, "log": [], "restarts": 0 })));
        };
        let s = h.status();
        let tools: Vec<Value> = s.catalog.tools.iter().map(|t| json!({ "name": t["name"], "description": t["description"], "inputSchema": t["inputSchema"] })).collect();
        let log: Vec<Value> = s.log.iter().map(|l| json!({ "id": l.id, "t": l.t, "level": l.level, "text": l.text })).collect();
        Some(merge(base, json!({
            "state": s.state.as_str(), "error": s.error, "retryAt": s.retry_at, "attempts": s.attempts,
            "pid": s.pid, "startedAt": s.started_at, "restarts": s.restarts,
            "tools": tools, "resources": s.catalog.resources.len(), "prompts": s.catalog.prompts.len(),
            "instructionsLength": s.instructions.as_ref().map_or(0, |i| i.chars().count()),
            "log": log, "memory": if s.state == State::Ready { mem } else { None },
        })))
    }

    pub fn mcps_json(&self) -> Vec<Value> {
        let names: Vec<String> = self.cfg.read().unwrap().mcps.keys().cloned().collect();
        names.iter().filter_map(|n| self.mcp_json(n)).collect()
    }

    pub fn services_json(&self) -> Vec<Value> {
        let cfg = self.cfg.read().unwrap();
        cfg.services
            .iter()
            .map(|(n, s)| json!({
                "name": n,
                "mcps": s.mcps.iter().filter(|m| cfg.mcps.contains_key(*m)).collect::<Vec<_>>(),
                "sessions": self.sessions_on(|r| *r == Route::Named(n.clone())),
            }))
            .collect()
    }

    pub fn snapshot_json(&self, with_calls: bool) -> Value {
        let mut v = json!({ "core": self.core_json(), "mcps": self.mcps_json(), "services": self.services_json() });
        if with_calls {
            v["calls"] = json!(self.calls.recent(0, 3000));
        }
        v
    }

    // ── 改配置 ────────────────────────────────────────────────

    /// 改配置：在副本上改、校验、落盘，成功了才替换内存里的，然后 reconcile。配置文件读不了时拒绝一切写入。
    pub fn mutate<T>(self: &Arc<Self>, f: impl FnOnce(&mut ConfigFile) -> Result<T, crate::control::CtlError>) -> Result<T, crate::control::CtlError> {
        if let Some(e) = self.config_error() {
            return Err(crate::control::CtlError::new(409, "config_unreadable", format!("配置文件读不了，先修好它：{e}")));
        }
        let mut next = self.config();
        let out = f(&mut next)?;
        config::save(&next).map_err(|e| crate::control::CtlError::new(500, "save_failed", e))?;
        let port_changed = next.port != self.cfg.read().unwrap().port;
        *self.cfg.write().unwrap() = next.clone();
        if port_changed {
            let _ = self.port_tx.send(next.port);
        }
        self.reconcile();
        self.events.emit(Event::Services);
        Ok(out)
    }

    /// 重新读配置文件（手改过之后）。
    pub fn reload(self: &Arc<Self>) {
        let loaded = config::load();
        let port = loaded.cfg.port;
        *self.config_error.write().unwrap() = loaded.error;
        *self.cfg.write().unwrap() = loaded.cfg;
        let _ = self.port_tx.send_if_modified(|p| std::mem::replace(p, port) != port);
        self.reconcile();
        self.events.emit(Event::Snapshot);
    }

    pub fn record_call(&self, c: crate::calls::NewCall) {
        let v = self.calls.record(c);
        self.events.emit(Event::Calls(vec![v]));
    }

    // ── 内存 ──────────────────────────────────────────────────

    /// 每 5 秒量一次（只在有界面订阅时量，没人看就不花这个开销）。
    pub fn spawn_memory_sampler(self: &Arc<Self>) {
        let reg = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(5));
            loop {
                tick.tick().await;
                if !reg.events.has_subscribers() {
                    continue;
                }
                let pids: Vec<(String, u32)> = reg.ups.read().unwrap().iter().filter_map(|(n, u)| Some((n.clone(), u.handle.status().pid?))).collect();
                let table = tokio::task::spawn_blocking(crate::platform::process_table).await.unwrap_or_default();
                let me = std::process::id();
                let core = table.iter().find(|p| p.pid == me).map(|p| p.rss);
                let mcps: HashMap<String, u64> = pids.into_iter().filter_map(|(n, pid)| Some((n, crate::platform::tree_rss(&table, pid)?))).collect();
                *reg.memory.lock().unwrap() = (core, mcps.clone());
                reg.events.emit(Event::Memory(json!({ "core": core, "mcps": mcps })));
            }
        });
    }

    pub fn set_gateway(&self, port: u16, error: Option<String>) {
        {
            let mut g = self.gateway.lock().unwrap();
            g.port = port;
            g.error = error;
        }
        self.events.emit(Event::Core);
    }
}

fn merge(mut a: Value, b: Value) -> Value {
    if let (Some(a), Value::Object(b)) = (a.as_object_mut(), b) {
        a.extend(b);
    }
    a
}

/// 读旧版 sessions.json 的 id → 名字，过了过渡期或读不了就是空表。只在启动时读一次，新内核从不写它。
fn load_legacy_sessions() -> HashMap<String, String> {
    if legacy_sessions_expired() {
        return HashMap::new();
    }
    std::fs::read(crate::paths::sessions()).map(|b| parse_legacy_sessions(&b)).unwrap_or_default()
}

fn parse_legacy_sessions(bytes: &[u8]) -> HashMap<String, String> {
    serde_json::from_slice::<Vec<(String, LegacySession)>>(bytes)
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, s)| s.client != crate::northbound::UNKNOWN_CLIENT)
        .map(|(id, s)| (id, s.client))
        .collect()
}

/// 旧文件的修改时间就是旧内核最后一次写它的时间（约等于升级的时刻），超过 logfile::KEEP 算过期。文件不在也算。
fn legacy_sessions_expired() -> bool {
    let modified = std::fs::metadata(crate::paths::sessions()).and_then(|m| m.modified());
    match modified {
        Ok(t) => t.elapsed().unwrap_or_default() > crate::logfile::KEEP,
        Err(_) => true,
    }
}

/// 上游的清单变了之后重新拉（经它的 actor 发请求）。
async fn refetch(h: &UpstreamHandle) -> Option<Catalog> {
    async fn list(h: &UpstreamHandle, method: &str, key: &str) -> Vec<Value> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..20 {
            let params = cursor.as_ref().map_or(json!({}), |c| json!({ "cursor": c }));
            let Ok(m) = h.call(Message::request(Id::Num(1), method, Some(params)), upstream::LIST_TIMEOUT).await else { break };
            let Some(r) = m.result else { break };
            out.extend(r.get(key).and_then(Value::as_array).cloned().unwrap_or_default());
            cursor = r.get("nextCursor").and_then(Value::as_str).map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        out
    }
    let caps = h.status().capabilities;
    let mut c = h.status().catalog;
    if caps.get("tools").is_some() {
        c.tools = list(h, "tools/list", "tools").await;
    }
    if caps.get("prompts").is_some() {
        c.prompts = list(h, "prompts/list", "prompts").await;
    }
    if caps.get("resources").is_some() {
        c.resources = list(h, "resources/list", "resources").await;
        c.templates = list(h, "resources/templates/list", "resourceTemplates").await;
    }
    Some(c)
}

#[cfg(test)]
mod tests {
    #[test]
    fn 旧版会话文件只读出名字() {
        let raw = r#"[["a",{"client":"claude-code 2.1.332","route":{"kind":"single","name":"iterm"}}],
                      ["b",{"client":"未知客户端","route":{"kind":"default"}}],
                      ["c",{"client":"Cursor 1.0","route":{"kind":"named","name":"ios"}}]]"#;
        let m = super::parse_legacy_sessions(raw.as_bytes());
        assert_eq!(m.len(), 2);
        assert_eq!(m["a"], "claude-code 2.1.332");
        assert_eq!(m["c"], "Cursor 1.0");
        assert!(super::parse_legacy_sessions(b"not json").is_empty());
    }
}
