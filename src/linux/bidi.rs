//! Firefox WebDriver BiDi 客户端。
//!
//! 为什么单独一个模块：Firefox 的 `--remote-debugging-port` 起的是 **WebDriver BiDi**，
//! 不是 CDP。同一个端口、同样的 WS，但方法名、参数、事件格式全不同。
//! 用 CDP 客户端去连 BiDi 会得到"没有可用的页面目标"——协议错配。
//!
//! 设计：
//! - WS 帧编解码沿用 cdp.rs 的写法（零第三方依赖）
//! - **session 复用**：BiDi 只允许一个活动 session（实测 "Maximum number of active sessions"），
//!   所以 connect 时 new 一次，之后所有命令带 sessionId
//! - 页面语义靠 `script.evaluate` 跑**同一个 JS_BOOT**——那是纯 JS，与协议无关
//! - 网络事件从 BiDi 的 `network.responseStarted` 收，装进与 CDP 相同的 NetEvent 结构

use std::io::{Read, Write};
use std::net::TcpStream;

use serde_json::{json, Value};

use crate::util::log;

pub struct Bidi {
    stream: TcpStream,
    next_id: u64,
    session_id: String,
    context: String,
    pub net: Vec<super::cdp::NetEvent>,
    pub exceptions: Vec<String>,
}

impl Bidi {
    /// 连 Firefox remote agent，建 session，拿第一个 browsing context。
    pub fn connect(port: u16) -> Result<Bidi, String> {
        let stream = TcpStream::connect(("127.0.0.1", port))
            .map_err(|e| format!("连不上 BiDi 端口 {port}：{e}"))?;
        stream.set_nodelay(true).ok();
        stream.set_read_timeout(Some(std::time::Duration::from_secs(12))).ok();
        stream.set_write_timeout(Some(std::time::Duration::from_secs(5))).ok();
        let mut b = Bidi {
            stream,
            next_id: 1,
            session_id: String::new(),
            context: String::new(),
            net: Vec::new(),
            exceptions: Vec::new(),
        };
        // Firefox 要求握手**不带 Origin header**，否则 400（实测）
        b.handshake("/session", port)?;

        let r = b.call_raw("session.new", json!({"capabilities": {"alwaysMatch": {}}}))?;
        // BiDi 成功响应是 {"id":1,"result":{"sessionId":...}}，
        // 没有 CDP 那层 "result.value"——两种都兼容，别照抄 CDP 的嵌套。
        let sid = r.get("result")
            .and_then(|x| x.get("sessionId").or_else(|| x.get("value").and_then(|v| v.get("sessionId"))))
            .and_then(|x| x.as_str())
            .ok_or_else(|| format!("session.new 失败：{}", compact(&r, 200)))?;
        b.session_id = sid.to_string();

        // 订阅网络事件（net/har 要用）
        let _ = b.call_raw("session.subscribe", json!({"events": [
            "network.responseStarted", "network.responseCompleted", "network.fetchError"
        ]}));

        let r = b.call_raw("browsingContext.getTree", json!({}))?;
        if let Some(ctx) = r.get("result")
            .and_then(|x| x.get("contexts").or_else(|| x.get("value").and_then(|v| v.get("contexts"))))
            .and_then(|x| x.get(0))
            .and_then(|x| x.get("context")).and_then(|x| x.as_str())
        {
            b.context = ctx.to_string();
        }
        log(&format!("[bidi] session={} context={}", b.session_id, b.context));
        Ok(b)
    }

    fn handshake(&mut self, path: &str, port: u16) -> Result<(), String> {
        let key = "dGhlIHNhbXBsZSBub25jZQ==";
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        self.stream.write_all(req.as_bytes()).map_err(|e| format!("BiDi WS 握手写失败：{e}"))?;
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        while !buf.ends_with(b"\r\n\r\n") {
            if self.stream.read(&mut byte).map_err(|e| format!("BiDi WS 握手读失败：{e}"))? == 0 {
                return Err("BiDi WS 握手被对端关闭".into());
            }
            buf.push(byte[0]);
            if buf.len() > 8192 { return Err("BiDi WS 握手响应过长".into()); }
        }
        let head = String::from_utf8_lossy(&buf);
        if !head.starts_with("HTTP/1.1 101") {
            return Err(format!("BiDi WS 握手失败：{}", head.lines().next().unwrap_or("")));
        }
        Ok(())
    }

    fn send_text(&mut self, payload: &str) -> Result<(), String> {
        let data = payload.as_bytes();
        let mut frame = Vec::with_capacity(data.len() + 14);
        frame.push(0x81);
        let n = data.len();
        if n < 126 {
            frame.push(0x80 | n as u8);
        } else if n < 65536 {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(n as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(n as u64).to_be_bytes());
        }
        let mask = [0x12u8, 0x34, 0x56, 0x78];
        frame.extend_from_slice(&mask);
        for (i, b) in data.iter().enumerate() { frame.push(b ^ mask[i % 4]); }
        self.stream.write_all(&frame).map_err(|e| format!("BiDi 发送失败：{e}"))
    }

    fn recv_text(&mut self) -> Result<String, String> {
        loop {
            let mut h = [0u8; 2];
            self.stream.read_exact(&mut h).map_err(|e| format!("BiDi 读头失败：{e}"))?;
            let opcode = h[0] & 0x0f;
            let masked = h[1] & 0x80 != 0;
            let mut len = (h[1] & 0x7f) as usize;
            if len == 126 {
                let mut b = [0u8; 2];
                self.stream.read_exact(&mut b).map_err(|e| e.to_string())?;
                len = u16::from_be_bytes(b) as usize;
            } else if len == 127 {
                let mut b = [0u8; 8];
                self.stream.read_exact(&mut b).map_err(|e| e.to_string())?;
                len = u64::from_be_bytes(b) as usize;
            }
            let mask = if masked {
                let mut m = [0u8; 4];
                self.stream.read_exact(&mut m).map_err(|e| e.to_string())?;
                Some(m)
            } else { None };
            let mut data = vec![0u8; len];
            self.stream.read_exact(&mut data).map_err(|e| format!("BiDi 读体失败：{e}"))?;
            if let Some(m) = mask {
                for (i, b) in data.iter_mut().enumerate() { *b ^= m[i % 4]; }
            }
            match opcode {
                0x1 => return Ok(String::from_utf8_lossy(&data).to_string()),
                0x8 => return Err("BiDi 连接被对端关闭".into()),
                _ => continue,
            }
        }
    }

    /// 发一条 BiDi 命令，跳过事件消息，等匹配的 id。
    fn call_raw(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let mut msg = json!({"id": id, "method": method, "params": params});
        if !self.session_id.is_empty() && method != "session.new" {
            msg["sessionId"] = json!(self.session_id);
        }
        self.send_text(&msg.to_string())?;
        loop {
            let txt = self.recv_text()?;
            let v: Value = serde_json::from_str(&txt)
                .map_err(|e| format!("BiDi 回执不是 JSON：{e}"))?;
            // 事件消息没有 id，顺手收进 net/exceptions
            if v.get("id").is_none() {
                self.collect_event(&v);
                continue;
            }
            if v.get("id").and_then(|x| x.as_u64()) != Some(id) { continue; }
            if v.get("type").and_then(|x| x.as_str()) == Some("error") {
                return Err(format!("BiDi {method} 失败：{}",
                    v.get("message").and_then(|x| x.as_str()).unwrap_or("unknown")));
            }
            return Ok(v);
        }
    }

    fn collect_event(&mut self, v: &Value) {
        let method = v.get("method").and_then(|x| x.as_str()).unwrap_or("");
        if method == "network.responseStarted" || method == "network.responseCompleted" {
            if let Some(p) = v.get("params") {
                let url = p.get("request").and_then(|x| x.get("url"))
                    .and_then(|x| x.as_str()).unwrap_or("").to_string();
                let status = p.get("response").and_then(|x| x.get("status"))
                    .and_then(|x| x.as_u64()).map(|x| x as u16);
                self.net.push(super::cdp::NetEvent {
                    request_id: p.get("request").and_then(|x| x.get("request"))
                        .and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    method: p.get("request").and_then(|x| x.get("method"))
                        .and_then(|x| x.as_str()).unwrap_or("GET").to_string(),
                    url, status, error: String::new(), started_ms: now_ms(),
                });
            }
        } else if method == "network.fetchError" {
            self.net.push(super::cdp::NetEvent {
                request_id: String::new(), method: String::new(), url: String::new(),
                status: None,
                error: v.get("params").and_then(|x| x.get("errorText"))
                    .and_then(|x| x.as_str()).unwrap_or("fetch error").to_string(),
                started_ms: now_ms(),
            });
        }
    }

    /// 在页面上下文里执行 JS，返回字符串结果。
    pub fn evaluate(&mut self, expr: &str) -> Result<String, String> {
        let r = self.call_raw("script.evaluate", json!({
            "expression": expr,
            "target": {"context": self.context},
            "awaitPromise": false,
            "resultOwnership": "none"
        }))?;
        // BiDi script.evaluate 成功响应：
        // {"result":{"type":"string","value":"...","realm":"..."},"type":"success"}
        // BiDi script.evaluate 成功响应：
        // {"result":{"type":"string","value":"...","realm":"..."},"type":"success"}
        // 只取内层 value 字符串，不要把 realm/type 这些元数据吐给 agent。
        // 实测响应有两层可能：
        // A) {"result":{"type":"string","value":"...","realm":"..."}}
        // B) {"result":{"result":{"type":"string","value":"..."}}}
        // 先试 B 的内层，再试 A；绝不能 fallback 到整个对象（会把 realm 元数据吐给 agent）
        let outer = r.get("result");
        let inner = outer.and_then(|x| x.get("result").and_then(|y| y.get("value")))
            .or_else(|| outer.and_then(|x| x.get("value")));
        match inner {
            Some(Value::String(s)) => Ok(s.clone()),
            Some(Value::Null) | None => Ok(String::new()),
            Some(Value::Bool(b)) => Ok(b.to_string()),
            Some(Value::Number(n)) => Ok(n.to_string()),
            Some(v) => Ok(v.to_string()),
        }
    }

    /// 导航到 URL（browsingContext.navigate 会等 load 完成）。
    pub fn goto(&mut self, url: &str) -> Result<(), String> {
        let r = self.call_raw("browsingContext.navigate", json!({
            "context": self.context, "url": url, "wait": "complete"
        }))?;
        if r.get("type").and_then(|x| x.as_str()) == Some("error") {
            return Err(format!("BiDi goto 失败：{}", compact(&r, 160)));
        }
        Ok(())
    }

    pub fn url(&mut self) -> String {
        self.evaluate("location.href").unwrap_or_default()
    }

    pub fn title(&mut self) -> String {
        self.evaluate("document.title").unwrap_or_default()
    }


    /// 与 cdp::net_log 同格式，避免两套输出让 agent 写两套解析。
    pub fn net_log(&self, n: usize) -> String {
        if self.net.is_empty() {
            return "（还没有网络请求；BiDi network 事件订阅后发起的才会记录）".into();
        }
        let from = self.net.len().saturating_sub(n.min(100));
        let mut out = format!("共 {} 条，最近 {} 条：", self.net.len(), self.net.len() - from);
        for e in &self.net[from..] {
            let url: String = e.url.chars().take(120).collect();
            let state = if !e.error.is_empty() {
                format!("ERR {}", e.error)
            } else {
                match e.status {
                    Some(s) => format!("{s}"),
                    None => "->".to_string(),
                }
            };
            out.push_str(&format!("\n{state} {} {url}", e.method));
        }
        out
    }

    pub fn har_json(&self) -> String {
        let entries: Vec<Value> = self.net.iter().map(|e| json!({
            "startedDateTime": format!("{}Z", e.started_ms),
            "time": 0,
            "request": {"method": e.method, "url": e.url,
                        "httpVersion": "HTTP/1.1", "headers": [], "queryString": [],
                        "cookies": [], "headersSize": -1, "bodySize": 0},
            "response": {"status": e.status.unwrap_or(0), "statusText": "",
                         "httpVersion": "HTTP/1.1", "headers": [], "cookies": [],
                         "content": {"size": 0, "mimeType": ""},
                         "redirectURL": "", "headersSize": -1, "bodySize": 0},
            "cache": {}, "timings": {"send": 0, "wait": 0, "receive": 0},
        })).collect();
        json!({
            "log": {"version": "1.2",
                    "creator": {"name": "AgentDesk-BiDi", "version": "0.1"},
                    "entries": entries}
        }).to_string()
    }

    pub fn net_clear(&mut self) { self.net.clear(); }

    pub fn context(&self) -> &str { &self.context }
    pub fn is_bidi(&self) -> bool { true }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn compact(v: &Value, n: usize) -> String {
    let s = v.to_string();
    if s.len() <= n { s } else { format!("{}…", &s[..n]) }
}
