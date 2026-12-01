//! CDP 通道：把"浏览器里的页面"读成一串 @eN，用编号点、用编号打字。
//!
//! 这是 agent-browser 那套体验在桌面这边的**确定性版本**：DOM 保证交互树是完整的，
//! 不像 AT-SPI 要看应用心情。所以浏览器任务优先走这条，a11y 只当兜底。
//!
//! 实现上尽量薄：
//! - 传输是 WebSocket（`--remote-debugging-port` 暴露的），握手 + 帧编解码手写，不引库；
//! - **页面负责格式化**：`snapshot` 的文本由页面里的一段 JS 拼好，Rust 只搬运字符串，
//!   不解析 JSON 树——这样既省 token 也省一堆解析代码；
//! - 编号（`@eN`）由页面里的 `window.__ad.refs` 持有，点击/输入都用编号，坐标不出页面。

use std::io::{Read, Write};
use std::net::TcpStream;

use crate::util::log;

/// 一条网络请求（CDP Network 域事件）
#[derive(Clone, Debug)]
pub struct NetEvent {
    pub request_id: String,
    pub method: String,
    pub url: String,
    pub status: Option<u16>,
    pub error: String,
    /// 请求发出的时间（unix 毫秒），HAR 要用
    pub started_ms: u64,
}

pub struct Cdp {
    stream: TcpStream,
    next_id: u64,
    pub net: Vec<NetEvent>,
    /// Runtime.exceptionThrown：点了之后页面报错，必须让 agent 看见
    pub exceptions: Vec<String>,
}

impl Cdp {
    /// 从 `<user-data-dir>/DevToolsActivePort` 里读到真实端口，再连页面。
    pub fn connect(port: u16) -> Result<Cdp, String> {
        let ws_path = page_target(port)?;
        let stream = TcpStream::connect(("127.0.0.1", port))
            .map_err(|e| format!("连不上 CDP 端口 {port}：{e}"))?;
        stream.set_nodelay(true).ok();
        // 一定要有超时：CDP 是长连接，对端不吭声时不能把整个 ctl 线程挂死（真挂死过）
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(15)))
            .ok();
        stream
            .set_write_timeout(Some(std::time::Duration::from_secs(5)))
            .ok();
        let mut cdp = Cdp {
            stream,
            next_id: 1,
            net: Vec::new(),
            exceptions: Vec::new(),
        };
        cdp.handshake(&ws_path)?;
        // 打开网络记录：之后每一次点击引发的请求都能查到
        let _ = cdp.call("Network.enable", "{}");
        let _ = cdp.call("Runtime.enable", "{}");
        Ok(cdp)
    }

    fn handshake(&mut self, path: &str) -> Result<(), String> {
        // 固定 key 也能过：服务端不校验它的来源，只要格式合法。
        let key = "dGhlIHNhbXBsZSBub25jZQ==";
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        self.stream
            .write_all(req.as_bytes())
            .map_err(|e| format!("WS 握手写失败：{e}"))?;
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        // 读到头部结束
        while !buf.ends_with(b"\r\n\r\n") {
            if self.stream.read(&mut byte).map_err(|e| format!("WS 握手读失败：{e}"))? == 0 {
                return Err("WS 握手被对端关闭".into());
            }
            buf.push(byte[0]);
            if buf.len() > 8192 {
                return Err("WS 握手响应过长".into());
            }
        }
        let head = String::from_utf8_lossy(&buf);
        if !head.starts_with("HTTP/1.1 101") {
            return Err(format!("WS 握手失败：{}", head.lines().next().unwrap_or("")));
        }
        Ok(())
    }

    fn send_text(&mut self, payload: &str) -> Result<(), String> {
        let data = payload.as_bytes();
        let mut frame = Vec::with_capacity(data.len() + 14);
        frame.push(0x81); // FIN + text
        let len = data.len();
        if len < 126 {
            frame.push(0x80 | len as u8);
        } else if len < 65536 {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        let mask = [0x12u8, 0x34, 0x56, 0x78];
        frame.extend_from_slice(&mask);
        for (i, b) in data.iter().enumerate() {
            frame.push(b ^ mask[i % 4]);
        }
        self.stream
            .write_all(&frame)
            .map_err(|e| format!("WS 发送失败：{e}"))
    }

    /// 读一条完整的文本消息（跳过 ping/pong）。
    fn recv_text(&mut self) -> Result<String, String> {
        loop {
            let mut h = [0u8; 2];
            self.stream
                .read_exact(&mut h)
                .map_err(|e| format!("WS 读头失败：{e}"))?;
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
            } else {
                None
            };
            let mut data = vec![0u8; len];
            self.stream
                .read_exact(&mut data)
                .map_err(|e| format!("WS 读体失败：{e}"))?;
            if let Some(m) = mask {
                for (i, b) in data.iter_mut().enumerate() {
                    *b ^= m[i % 4];
                }
            }
            match opcode {
                0x1 => return Ok(String::from_utf8_lossy(&data).to_string()),
                0x8 => return Err("CDP 连接被对端关闭".into()),
                _ => continue, // ping/pong/binary 都忽略
            }
        }
    }

    /// 发一条 CDP 命令，等它的回复，返回原始 JSON 文本。
    pub fn call(&mut self, method: &str, params: &str) -> Result<String, String> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = format!("{{\"id\":{id},\"method\":\"{method}\",\"params\":{params}}}");
        self.send_text(&msg)?;
        loop {
            let txt = self.recv_text()?;
            // 跳过事件（没有 id 的），只认自己那条回复
            // 必须精确匹配 id：`contains("\"id\":1")` 会把 id=15/100 也匹配上，
            // 导致拿到别的请求的结果（AX 桥接拿到 @e0/0x0 就是这个原因）。
            if resp_id(&txt) != Some(id) {
                self.record_net(&txt);
                continue;
            }
            return Ok(txt);
        }
    }

    /// 从 CDP 事件里摘出网络请求。没有 id 的消息就是事件。
    fn record_net(&mut self, raw: &str) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) else {
            return;
        };
        if v.get("method").and_then(|x| x.as_str()) == Some("Runtime.exceptionThrown") {
            let d = &v["params"]["exceptionDetails"];
            let text = d["text"].as_str().unwrap_or("");
            let desc = d["exception"]["description"].as_str().unwrap_or(text);
            if !desc.is_empty() {
                self.exceptions.push(desc.chars().take(200).collect());
                if self.exceptions.len() > 30 {
                    self.exceptions.remove(0);
                }
            }
            return;
        }
        let Some(method) = v.get("method").and_then(|x| x.as_str()) else {
            return;
        };
        let p = match v.get("params") {
            Some(p) => p,
            None => return,
        };
        match method {
            "Network.requestWillBeSent" => {
                let req = &p["request"];
                let url = req["url"].as_str().unwrap_or("").to_string();
                if url.is_empty() || url.starts_with("data:") {
                    return;
                }
                let rid = p["requestId"].as_str().unwrap_or("").to_string();
                let m = req["method"].as_str().unwrap_or("GET").to_string();
                self.net.push(NetEvent {
                    request_id: rid,
                    method: m,
                    url,
                    status: None,
                    error: String::new(),
                    started_ms: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64,
                });
                if self.net.len() > 500 {
                    self.net.remove(0);
                }
            }
            "Network.responseReceived" => {
                let rid = p["requestId"].as_str().unwrap_or("");
                let status = p["response"]["status"].as_u64().map(|s| s as u16);
                if let Some(e) = self.net.iter_mut().rev().find(|e| e.request_id == rid) {
                    e.status = status;
                }
            }
            "Network.loadingFailed" => {
                let rid = p["requestId"].as_str().unwrap_or("");
                let err = p["errorText"].as_str().unwrap_or("failed").to_string();
                if let Some(e) = self.net.iter_mut().rev().find(|e| e.request_id == rid) {
                    e.error = err;
                }
            }
            _ => {}
        }
    }

    /// 紧凑网络日志：点了没反应时，这是唯一能证明"请求到底发没发出去"的证据。
    pub fn net_log(&self, n: usize) -> String {
        if self.net.is_empty() {
            return "（还没有网络请求；Network.enable 之后发起的才会记录）".into();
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
                    None => "…".into(),
                }
            };
            out.push_str(&format!("\n{} {} -> {state}", e.method, url));
        }
        out
    }

    /// 导出 HAR 1.2。agent-browser 有 HAR，我们没有就等于"点了没反应"查完就丢。
    pub fn har_json(&self) -> String {
        let entries: Vec<serde_json::Value> = self
            .net
            .iter()
            .map(|e| {
                serde_json::json!({
                    "startedDateTime": iso8601(e.started_ms),
                    "time": 0,
                    "request": {
                        "method": e.method,
                        "url": e.url,
                        "httpVersion": "HTTP/1.1",
                        "headers": [],
                        "queryString": [],
                        "cookies": [],
                        "headersSize": -1,
                        "bodySize": -1
                    },
                    "response": {
                        "status": e.status.unwrap_or(0),
                        "statusText": e.error,
                        "httpVersion": "HTTP/1.1",
                        "headers": [],
                        "cookies": [],
                        "content": {"size": 0, "mimeType": ""},
                        "redirectURL": "",
                        "headersSize": -1,
                        "bodySize": -1
                    },
                    "cache": {},
                    "timings": {"send": 0, "wait": 0, "receive": 0}
                })
            })
            .collect();
        serde_json::json!({
            "log": {
                "version": "1.2",
                "creator": {"name": "agentdesk", "version": env!("CARGO_PKG_VERSION")},
                "pages": [],
                "entries": entries
            }
        })
        .to_string()
    }

    /// 取走新异常（取完清空），点击反馈用
    pub fn take_exceptions(&mut self) -> Vec<String> {
        std::mem::take(&mut self.exceptions)
    }

    pub fn net_clear(&mut self) {
        self.net.clear();
    }

    /// Runtime.evaluate 一个表达式，返回它的字符串值（或错误文本）。
    pub fn eval(&mut self, expr: &str) -> Result<String, String> {
        let params = format!(
            "{{\"expression\":{},\"returnByValue\":true,\"awaitPromise\":false}}",
            json_str(expr)
        );
        let raw = self.call("Runtime.evaluate", &params)?;
        if let Some(e) = extract_string(&raw, "\"exceptionDetails\"") {
            let _ = e;
        }
        if raw.contains("\"exceptionDetails\"") {
            return Err(format!(
                "页面里报错：{}",
                extract_string(&raw, "\"description\":").unwrap_or_else(|| "（无详情）".into())
            ));
        }
        extract_string(&raw, "\"value\":").ok_or_else(|| format!("拿不到返回值：{raw}"))
    }

    /// AX（无障碍）语义快照：拿 CDP 计算后的可访问名字，并桥回 DOM 拿到可操作的 @eN。
    ///
    /// 之前这条桥接一直返回 0|0,0 0x0，根因是 CDP 响应的 id 用 contains 前缀匹配，
    /// 拿到的是别的请求的回复。resp_id 修成"只认顶层 {"id":N"后桥接可用。
    pub fn ax_snapshot(&mut self) -> Result<String, String> {
        self.call("Accessibility.enable", "{}")?;
        let raw = self.call("Accessibility.getFullAXTree", "{}")?;
        let v: serde_json::Value =
            serde_json::from_str(&raw).map_err(|e| format!("解析 AX 树失败：{e}"))?;
        let nodes = v
            .get("result")
            .and_then(|r| r.get("nodes"))
            .and_then(|n| n.as_array())
            .ok_or_else(|| "AX 响应里没有 nodes".to_string())?;

        const INTERACTIVE: &[&str] = &[
            "button", "link", "textbox", "searchbox", "checkbox", "radio",
            "combobox", "listbox", "menuitem", "tab", "slider", "spinbutton",
            "switch", "heading", "image", "gridcell", "row",
        ];
        // 容器不占编号，但要把名字打出来：agent 得知道某个按钮属于哪个弹窗/菜单。
        const CONTAINERS: &[&str] = &[
            "dialog", "alertdialog", "menu", "menubar", "group", "tabpanel",
            "alert", "toolbar", "list", "table", "form", "navigation", "banner",
        ];

        // 先建父子关系：CDP 只在父节点上给 childIds，没有 parentId
        let mut parent_of: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        for n in nodes {
            let Some(pid) = n.get("nodeId").and_then(|x| x.as_str()) else { continue };
            if let Some(children) = n.get("childIds").and_then(|x| x.as_array()) {
                for c in children {
                    if let Some(cid) = c.as_str() {
                        parent_of.insert(cid.to_string(), pid.to_string());
                    }
                }
            }
        }
        let depth_of = |id: &str| -> usize {
            let mut d = 0usize;
            let mut cur = id.to_string();
            while let Some(p) = parent_of.get(&cur) {
                d += 1;
                cur = p.clone();
                if d > 12 {
                    break;
                }
            }
            d.saturating_sub(1)
        };

        let mut out = Vec::new();
        for n in nodes {
            if n.get("ignored").and_then(|x| x.as_bool()).unwrap_or(false) {
                continue;
            }
            let role = n
                .get("role")
                .and_then(|r| r.get("value"))
                .and_then(|x| x.as_str())
                .unwrap_or("");
            let name = n
                .get("name")
                .and_then(|r| r.get("value"))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if name.is_empty() || (!INTERACTIVE.contains(&role) && !CONTAINERS.contains(&role)) {
                continue;
            }
            let node_id = n.get("nodeId").and_then(|x| x.as_str()).unwrap_or("");
            let pad = "  ".repeat(depth_of(node_id).min(6));

            if CONTAINERS.contains(&role) {
                out.push(format!("{pad}* {role} \"{name}\""));
                continue;
            }

            let backend = n
                .get("backendDOMNodeId")
                .and_then(|x| x.as_u64())
                .unwrap_or(0);
            if backend == 0 {
                out.push(format!("{pad}- {role} \"{name}\" (无 DOM)"));
                continue;
            }
            let r = self.call("DOM.resolveNode", &format!("{{\"backendNodeId\":{backend}}}"))?;
            let rv: serde_json::Value = serde_json::from_str(&r)
                .map_err(|e| format!("解析 resolveNode 失败：{e}"))?;
            let oid = rv
                .get("result")
                .and_then(|x| x.get("object"))
                .and_then(|x| x.get("objectId"))
                .and_then(|x| x.as_str())
                .map(|x| x.to_string());
            let Some(oid) = oid else { continue };
            // Runtime.callFunctionOn 把 objectId 绑到 this，不是第一个参数
            let params = format!(
                "{{\"objectId\":{},\"functionDeclaration\":\"function(){{return window.__adRegisterAx(this)}}\",\"returnByValue\":true}}",
                json_str(&oid)
            );
            let rr = self.call("Runtime.callFunctionOn", &params)?;
            let rr_v: serde_json::Value = serde_json::from_str(&rr)
                .map_err(|e| format!("解析 callFunctionOn 失败：{e}"))?;
            let info = rr_v
                .get("result")
                .and_then(|x| x.get("result"))
                .and_then(|x| x.get("value"))
                .and_then(|x| x.as_str())
                .unwrap_or("0|0,0 0x0")
                .to_string();
            let (id, geo) = info.split_once('|').unwrap_or(("0", "0,0 0x0"));
            if id == "0" {
                out.push(format!("{pad}- {role} \"{name}\" (桥接失败)"));
            } else {
                out.push(format!("{pad}@e{id} {role} \"{name}\" {geo}"));
            }
            if out.len() >= 80 {
                break;
            }
        }
        if out.is_empty() {
            return Ok("(AX 树里没有可交互节点)".into());
        }
        Ok(format!(
            "[AX 语义] 计算后的可访问名字；@eN 可以直接 click/type，* 是容器\n{}",
            out.join("\n")
        ))
    }}

/// `/json/list` 里挑第一个 type=page 的 webSocketDebuggerUrl 的路径部分。
fn page_target(port: u16) -> Result<String, String> {
    let mut s = TcpStream::connect(("127.0.0.1", port))
        .map_err(|e| format!("连不上 {port}：{e}"))?;
    s.set_read_timeout(Some(std::time::Duration::from_secs(5))).ok();
    s.set_write_timeout(Some(std::time::Duration::from_secs(5))).ok();
    let req = format!("GET /json/list HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    // 不用 read_to_string：Chromium 的 DevTools HTTP 服务不一定按 Connection: close 收尾，
    // 会一直挂着等下一个请求（实测把 ctl 线程卡了 60 秒）。超时就当读完。
    let mut body = String::new();
    let mut buf = [0u8; 4096];
    loop {
        match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => body.push_str(&String::from_utf8_lossy(&buf[..n])),
            Err(_) => break,
        }
        if body.contains("]") && body.contains("webSocketDebuggerUrl") {
            break;
        }
    }
    log(&format!("[cdp] /json/list 收到 {} 字节", body.len()));

    // 简单扫：每遇到 "type": "page" 就往前找最近的 ws 地址
    let mut best: Option<String> = None;
    for chunk in body.split('{') {
        if !chunk.contains("\"type\": \"page\"") && !chunk.contains("\"type\":\"page\"") {
            continue;
        }
        if let Some(i) = chunk.find("ws://") {
            let rest = &chunk[i..];
            if let Some(j) = rest.find('"') {
                best = Some(rest[..j].to_string());
            }
        }
    }
    let url = best.ok_or_else(|| {
        "CDP 里没有可用的页面目标（浏览器可能还没开标签页）".to_string()
    })?;
    // ws://host:port/devtools/page/xxx → 取路径
    let path = url
        .splitn(4, '/')
        .nth(3)
        .map(|p| format!("/{p}"))
        .ok_or_else(|| format!("WS 地址格式不对：{url}"))?;
    log(&format!("[cdp] 页面目标 {path}"));
    Ok(path)
}

/// 从 CDP 消息里精确取出 id 字段。
fn resp_id(raw: &str) -> Option<u64> {
    // 只认**顶层开头**的 id：CDP 回复恒为 {"id":N,...}。
    // 之前用 find("\"id\":") 会把 result 里嵌套的 id 当成消息 id，
    // 导致回复和请求错配（AX 桥接异常的根因）。
    let t = raw.trim_start();
    let rest = t.strip_prefix("{\"id\":")?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

pub fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// 从 JSON 文本里取 `"key":"..."` 的字符串值（跳过转义）。
fn extract_string(raw: &str, key: &str) -> Option<String> {
    let i = raw.find(key)?;
    let rest = &raw[i + key.len()..];
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                'u' => {
                    let hex: String = chars.by_ref().take(4).collect();
                    if let Ok(v) = u32::from_str_radix(&hex, 16) {
                        if let Some(ch) = char::from_u32(v) {
                            out.push(ch);
                        }
                    }
                }
                other => out.push(other),
            },
            c => out.push(c),
        }
    }
    None
}

/// 页面里注入的采集/操作函数。放在字符串里是为了"一次 evaluate 建好，后续只调用"。
pub const JS_BOOT: &str = r#"
(()=>{
  const SEL='a,button,input,select,textarea,summary,[role=button],[role=link],[role=tab],[role=checkbox],[role=radio],[role=menuitem],[role=combobox],[onclick],[contenteditable=true]';
  const FULL=SEL+',h1,h2,h3,label,li,td,th,[role=heading],[role=row],[role=cell]';
  window.__ad = window.__ad || {refs:{}};
  // 稳定编号：WeakMap 绑住元素本身，元素不变编号就不变。
  // 之前每次 snapshot 重新编号，agent 没法缓存计划——这是 agent-browser 的核心差别之一。
  if (!window.__adIds) { window.__adIds=new WeakMap(); window.__adNext=1; }
  // frame 上下文：按 document 对象给稳定编号，0=主文档
  if (!window.__adFrames) { window.__adFrames=new WeakMap(); window.__adFrameNext=1; }
  function frameIndexOf(e){
    const d=e.ownerDocument;
    if(!d || d===document) return 0;
    if(!window.__adFrames.has(d)) window.__adFrames.set(d, window.__adFrameNext++);
    return window.__adFrames.get(d);
  }

  function idOf(o){
    if (window.__adIds.has(o)) return window.__adIds.get(o);
    const id=window.__adNext++;
    window.__adIds.set(o,id);
    return id;
  }
  function labelOf(e){
    for (const a of ['aria-label','title','alt','placeholder']) {
      const v=e.getAttribute(a); if(v && v.trim()) return v.trim();
    }
    if (e.isContentEditable) return (e.innerText||'').trim();
    if (e.type==='checkbox' || e.type==='radio') {
      const lab=e.closest('label');
      return lab? lab.innerText.trim() : '';
    }
    if ('value' in e && e.value && e.tagName!=='BUTTON') return String(e.value);
    return (e.innerText||e.textContent||'').trim();
  }
  function flagsOf(e){
    const f=[];
    if (e.disabled) f.push('disabled');
    if (e.checked === true || e.getAttribute?.('aria-checked')==='true') f.push('checked');
    else if (e.type==='checkbox' || e.type==='radio' || e.getAttribute?.('role')==='checkbox') f.push('unchecked');
    if (e.getAttribute?.('aria-expanded')) f.push('expanded='+e.getAttribute('aria-expanded'));
    if (e===document.activeElement) f.push('focus');
    const r=e.getBoundingClientRect();
    if (r.bottom<0||r.top>innerHeight||r.right<0||r.left>innerWidth) f.push('offscreen');
    const txt=['text','search','email','password','url','tel','number'].includes(e.type)||e.tagName==='TEXTAREA';
    if (txt && e.value) f.push('val='+String(e.value).slice(0,32).replace(/\s+/g,' '));
    return f.length? ' '+f.join(' ') : '';
  }
  // querySelectorAll 不穿透 shadow DOM 和 iframe。真实页面里这俩很常见，
  // 漏掉就等于"按钮在页面上但快照里没有"。递归收集（只同源，跨域浏览器不让我们读）。
  function roots(){
    const out=[document], seen=new Set([document]);
    const walk=(root,depth)=>{
      if(depth>5) return;
      let els; try{ els=root.querySelectorAll('*'); }catch(e){ return; }
      for(const el of els){
        if(el.shadowRoot && !seen.has(el.shadowRoot)){ seen.add(el.shadowRoot); out.push(el.shadowRoot); walk(el.shadowRoot,depth+1); }
        if(el.tagName==='IFRAME'){
          try{ const d=el.contentDocument; if(d && !seen.has(d)){ seen.add(d); out.push(d); walk(d,depth+1);} }catch(e){}
        }
      }
    };
    walk(document,0);
    return out;
  }
  function pointOf(it){
    if (it.__adXY) return {x:it.x,y:it.y,el:document.elementFromPoint(it.x,it.y)};
    const e=it; try{ e.scrollIntoView({block:'center'}); }catch(err){}
    const r=e.getBoundingClientRect();
    return {x:r.x+r.width/2,y:r.y+r.height/2,el:e};
  }
  function fire(p){
    const e=p.el; if(!e) return 'err 那个坐标上没有元素';
    const o={bubbles:true,cancelable:true,clientX:p.x,clientY:p.y};
    e.dispatchEvent(new MouseEvent('mousedown',o));
    e.dispatchEvent(new MouseEvent('mouseup',o));
    e.dispatchEvent(new MouseEvent('click',o));
    return 'ok 点了 '+(e.tagName?e.tagName.toLowerCase():'坐标');
  }

  window.__adSetFrame = (n) => {
    window.__adFrame = (n===null || n==='reset' || n===undefined) ? null : Number(n);
    return 'ok frame='+(window.__adFrame===null?'all':window.__adFrame);
  };
  window.__adCollect = (full) => {
    const out=[];
    const sel=full?FULL:SEL;
    for (const root of roots()) {
      let list; try{ list=root.querySelectorAll(sel); }catch(e){ continue; }
      for (const e of list) {
        const r=e.getBoundingClientRect();
        if (r.width<2 || r.height<2) continue;
        const st=getComputedStyle(e);
        if (st.visibility==='hidden' || st.display==='none' || st.opacity==='0') continue;
        const nm=labelOf(e).replace(/\s+/g,' ').slice(0,48);
        if (!full && !nm && !e.matches(SEL)) continue;
        const fr=frameIndexOf(e);
        if (window.__adFrame != null && fr !== window.__adFrame) continue;
        const id=idOf(e);
        window.__ad.refs[id]=e;
        const tag=e.tagName.toLowerCase();
        const ty=e.type?('['+e.type+']'):'';
        out.push('[f'+fr+'] @e'+id+' '+tag+ty+' "'+nm+'" '+Math.round(r.x)+','+Math.round(r.y)+' '+Math.round(r.width)+'x'+Math.round(r.height)+flagsOf(e));
      }
      if(out.length>=150) break;
    }
    for (const p of (window.__adPins||[])) {
      const id=idOf(p);
      window.__ad.refs[id]=p;
      out.push('@e'+id+' pin "'+p.label+'" '+p.x+','+p.y+' 1x1');
    }
    return out.length? out.join('\n') : '(页面上没有可交互元素)';
  };
  window.__adPin = (x,y,label) => {
    window.__adPins = window.__adPins || [];
    const p={__adXY:true,x:Math.round(x),y:Math.round(y),label:String(label||'手工坐标')};
    window.__adPins.push(p);
    return 'ok 已钉 @e'+idOf(p)+'（要看到它请重新 snapshot）';
  };
  // AX 树里的节点通过 objectId 桥接回来，注册成普通 @eN，点击/打字照旧可用
  window.__adRegisterAx = (e) => {
    if (true) return 'DIAG:'+(typeof e)+':'+(e&&e.nodeType)+':'+(e?Object.keys(e).slice(0,6).join(','):'null');
    // backendDOMNodeId 有时指向文本节点而不是元素，往上找最近的元素
    const el = (e && e.nodeType===1) ? e : (e && e.parentElement) ? e.parentElement : null;
    if (!el || !el.getBoundingClientRect) return '0|0,0 0x0';
    const id=idOf(el);
    window.__ad.refs[id]=el;
    const r=el.getBoundingClientRect();
    return id+'|'+Math.round(r.x)+','+Math.round(r.y)+' '+Math.round(r.width)+'x'+Math.round(r.height);
  };
  // AX 节点通过 objectId 桥回页面，注册成普通 @eN（resp_id 修好后这条路可用了）
  window.__adRegisterAx = (e) => {
    const el = (e && e.nodeType===1) ? e : (e && e.parentElement) ? e.parentElement : null;
    if (!el || !el.getBoundingClientRect) return '0|0,0 0x0';
    const id=idOf(el);
    window.__ad.refs[id]=el;
    const r=el.getBoundingClientRect();
    return id+'|'+Math.round(r.x)+','+Math.round(r.y)+' '+Math.round(r.width)+'x'+Math.round(r.height);
  };
  window.__adGuard = (n) => {
    const it=window.__ad.refs[n]; if(!it || it.__adXY) return 'ok';
    const nm=((it.innerText||'')+' '+(it.getAttribute('aria-label')||'')+' '+(it.title||'')+' '+(it.id||'')).toLowerCase();
    const keys=['删除','移除','清空','支付','付款','购买','下单','提交订单','注销','重置','格式化','永久删除','不可逆',
                'delete','remove','purge','erase','pay now','purchase','checkout','place order','format disk','permanently'];
    const hit=keys.filter(k=>nm.includes(k));
    return hit.length? ('危险:'+hit.join(',')) : 'ok';
  };
  window.__adClick = (n) => {
    const it=window.__ad.refs[n]; if(!it) return 'err 没有 @e'+n+'（先 snapshot）';
    return fire(pointOf(it));
  };
  window.__adType = (n,s) => {
    const it=window.__ad.refs[n]; if(!it) return 'err 没有 @e'+n+'（先 snapshot）';
    let e = it.__adXY ? document.elementFromPoint(it.x,it.y) : it;
    if(!e || (!('value' in e) && !e.isContentEditable)) return 'err @e'+n+' 不是输入框';
    e.focus();
    if (e.isContentEditable) e.textContent=s; else e.value=s;
    e.dispatchEvent(new Event('input',{bubbles:true}));
    e.dispatchEvent(new Event('change',{bubbles:true}));
    return 'ok 输入了 '+s.length+' 字符';
  };
  return 'boot ok';
})()
"#;


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resp_id_must_not_match_prefix() {
        // 血案：contains("\"id\":1") 会匹配 id=15/100，拿到别的请求的结果
        assert_eq!(resp_id("{\"id\":1,\"result\":{}}"), Some(1));
        assert_eq!(resp_id("{\"id\":15,\"result\":{}}"), Some(15));
        assert_eq!(resp_id("{\"id\":100,\"result\":{}}"), Some(100));
        assert_eq!(resp_id("{\"result\":{\"id\":7}}"), None);
    }

    #[test]
    fn json_str_escapes() {
        assert_eq!(json_str("a\"b\\c\nd"), "\"a\\\"b\\\\c\\nd\"");
        assert_eq!(json_str("中文"), "\"中文\"");
    }

    #[test]
    fn extract_string_handles_escapes() {
        let raw = r#"{"id":1,"result":{"result":{"type":"string","value":"a\nb\"c"}}}"#;
        assert_eq!(extract_string(raw, "\"value\":"), Some("a\nb\"c".into()));
        assert_eq!(extract_string(raw, "\"missing\":"), None);
    }

}


/// unix 毫秒 → UTC ISO8601（HAR 要求的格式）。不引 chrono，手算民用日期。
fn iso8601(ms: u64) -> String {
    let secs = ms / 1000;
    let millis = ms % 1000;
    let days = (secs / 86400) as i64;
    let sod = secs % 86400;
    // Howard Hinnant 的 civil_from_days
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        y,
        m,
        d,
        sod / 3600,
        sod / 60 % 60,
        sod % 60,
        millis
    )
}

#[cfg(test)]
mod har_tests {
    use super::*;

    #[test]
    fn iso8601_known_value() {
        // 1614270449000 → 2021-02-25T16:27:29.000Z（用 Python datetime.utcfromtimestamp 独立核对过）
        assert_eq!(iso8601(1614270449000), "2021-02-25T16:27:29.000Z");
        assert_eq!(iso8601(0), "1970-01-01T00:00:00.000Z");
    }

}
