//! 无窗口预览：把虚拟桌面推到浏览器里，主桌面上一个窗口都不出现。
//!
//! 这是"完全不影响主桌面"的另一条路——不靠把窗口变小/变透明，而是**根本没有窗口**。
//! 帧走 `multipart/x-mixed-replace`（浏览器原生支持的 MJPEG 那套），
//! 输入走普通 GET 请求，不需要 WebSocket。
//!
//! 帧编码用 JPEG（jpeg-encoder，纯 Rust/MIT）：原来用 BMP 是因为浏览器 `<img>` 认它、
//! 省一个依赖，代价是 900x506 一帧就 1.8MB。实测改 JPEG q=72 后约 90KB，
//! 体积小 20 倍；这正是 multipart/x-mixed-replace 名字里的 MJPEG。

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use super::App;
use crate::util::log;

const MAX_CONN: usize = 8;

/// 随机 token：所有请求都要带 `?t=<token>`。
/// 端口只绑回环，但"回环"不等于安全——本机任何进程都能连上来驱动你的桌面。
/// 没有 token 的话，随便哪个脚本 curl 一下就能替你点按钮。
pub fn make_token() -> String {
    use std::io::Read;
    let mut buf = [0u8; 8];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut buf);
    } else {
        for (i, b) in buf.iter_mut().enumerate() {
            *b = (std::process::id() as usize >> i) as u8 ^ (i as u8).wrapping_mul(97);
        }
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn serve(app: Arc<Mutex<App>>, port: u16, token: String) {
    let addr = format!("127.0.0.1:{port}");
    let listener = match TcpListener::bind(&addr) {
        Ok(l) => l,
        Err(e) => {
            log(&format!("[http] 监听 {addr} 失败：{e}（预览服务不启用）"));
            return;
        }
    };
    log(&format!(
        "[http] 无窗口预览就绪：http://{addr}/?t={token} （带 token 才能访问；主桌面无窗口）"
    ));
    let live = Arc::new(Mutex::new(0usize));
    for s in listener.incoming() {
        let Ok(s) = s else { continue };
        {
            let mut n = live.lock().unwrap();
            if *n >= MAX_CONN {
                log(&format!("[http] 连接数已达上限 {MAX_CONN}"));
                continue;
            }
            *n += 1;
        }
        let app = app.clone();
        let live2 = live.clone();
        let tk = token.clone();
        std::thread::spawn(move || {
            let _ = handle(s, app, &tk);
            *live2.lock().unwrap() -= 1;
        });
    }
}

fn handle(mut s: TcpStream, app: Arc<Mutex<App>>, token: &str) -> std::io::Result<()> {
    let mut rd = BufReader::new(s.try_clone()?);
    let mut line = String::new();
    rd.read_line(&mut line)?;
    // 头读完就够（我们只用 GET + query，不读 body）
    loop {
        let mut h = String::new();
        if rd.read_line(&mut h)? == 0 || h.trim().is_empty() {
            break;
        }
    }
    let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
    let (route, query) = path.split_once('?').unwrap_or((path.as_str(), ""));
    if get_q(query, "t").as_deref() != Some(token) {
        let body = "403 缺少或错误的 token（看启动日志里的带 ?t= 的地址）\n";
        let _ = write!(
            s,
            "HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        return Ok(());
    }
    match route {
        "/" => {
            let html = PAGE
                .replace("%PORT%", &s.local_addr()?.port().to_string())
                .replace("%TOKEN%", token);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                html.len(),
                html
            );
            s.write_all(resp.as_bytes())?;
        }
        "/stream" => {
            s.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: multipart/x-mixed-replace; boundary=fr\r\nCache-Control: no-store\r\n\r\n",
            )?;
            let w: usize = get_q(query, "w").and_then(|v| v.parse().ok()).unwrap_or(900).clamp(320, 1600);
            loop {
                let Some(shot) = latest(&app) else {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    continue;
                };
                let dh = (shot.h * w / shot.w.max(1)).max(1);
                let scaled = super::x11::scale_to(&shot, w, dh);
                // BGRA → RGB：jpeg-encoder 吃 RGB，顺便把通道顺序摆正
                let mut rgb = Vec::with_capacity(w * dh * 3);
                for px in scaled.chunks_exact(4) {
                    rgb.push(px[2]);
                    rgb.push(px[1]);
                    rgb.push(px[0]);
                }
                let mut jpg = Vec::with_capacity(rgb.len() / 8);
                if jpeg_encoder::Encoder::new(&mut jpg, 72)
                    .encode(&rgb, w as u16, dh as u16, jpeg_encoder::ColorType::Rgb)
                    .is_err()
                {
                    log("[http] JPEG 编码失败，断开这一路预览");
                    break;
                }
                if write!(s, "--fr\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n", jpg.len()).is_err() {
                    break;
                }
                if s.write_all(&jpg).is_err() || s.write_all(b"\r\n").is_err() {
                    break;
                }
                let _ = s.flush();
                std::thread::sleep(std::time::Duration::from_millis(120));
            }
        }
        "/in" => {
            let msg = input(&app, query);
            let body = format!("{msg}\n");
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            s.write_all(resp.as_bytes())?;
        }
        _ => {
            s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")?;
        }
    }
    Ok(())
}

fn latest(app: &Arc<Mutex<App>>) -> Option<super::x11::Shot> {
    let last = {
        let a = app.lock().unwrap();
        let idx = super::active_index().min(a.tasks.len().checked_sub(1)?);
        a.tasks[idx].last.clone()
    };
    last.lock().ok().and_then(|g| g.clone())
}

fn input(app: &Arc<Mutex<App>>, q: &str) -> String {
    let cmd = get_q(q, "c").unwrap_or_default();
    let xs = {
        let a = app.lock().unwrap();
        match a.tasks.len().checked_sub(1) {
            Some(_) => {
                let idx = super::active_index().min(a.tasks.len() - 1);
                Some((a.tasks[idx].xs.clone(), a.tasks[idx].size()))
            }
            None => None,
        }
    };
    let Some((xs, (dw, dh))) = xs else {
        return "err 没有任务".into();
    };
    let Some(xs) = xs else {
        return "err HTTP 点击只支持有桌面的任务；headless 模式请用 ctl click @eN".into();
    };
    let Ok(d) = xs.lock() else {
        return "err 桌面连接被占".into();
    };
    match cmd.as_str() {
        "click" => {
            let x: i32 = get_q(q, "x").and_then(|v| v.parse().ok()).unwrap_or(0);
            let y: i32 = get_q(q, "y").and_then(|v| v.parse().ok()).unwrap_or(0);
            let iw: i32 = get_q(q, "w").and_then(|v| v.parse().ok()).unwrap_or(900);
            let ih: i32 = get_q(q, "h").and_then(|v| v.parse().ok()).unwrap_or(1);
            // 图上的坐标 → 桌面坐标。图是等比缩放的，所以要按各自的比例换算。
            let dx = x * dw as i32 / iw.max(1);
            let dy = y * dh as i32 / ih.max(1);
            d.move_to(dx, dy);
            d.button(1, true);
            std::thread::sleep(std::time::Duration::from_millis(20));
            d.button(1, false);
            format!("ok click {dx},{dy}")
        }
        "type" => {
            let s = get_q(q, "s").map(|v| percent_decode(&v)).unwrap_or_default();
            match d.type_text(&s) {
                Ok((ok, skipped)) => format!("ok type {ok}（跳过 {skipped}）"),
                Err(e) => format!("err {e}"),
            }
        }
        "key" => {
            let k = get_q(q, "k").unwrap_or_default();
            match d.key_name(&k, true).and_then(|_| d.key_name(&k, false)) {
                Ok(_) => format!("ok key {k}"),
                Err(e) => format!("err {e}"),
            }
        }
        _ => "err 未知指令".into(),
    }
}

fn get_q(q: &str, key: &str) -> Option<String> {
    for kv in q.split('&') {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        if k == key {
            return Some(v.to_string());
        }
    }
    None
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                let hex = std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("00");
                out.push(u8::from_str_radix(hex, 16).unwrap_or(b'?'));
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

const PAGE: &str = r#"<!doctype html><meta charset=utf-8>
<title>AgentDesk · 虚拟桌面</title>
<style>
html,body{margin:0;height:100%;background:#11151c;color:#c9d1d9;font:13px/1.5 ui-sans-serif,system-ui,sans-serif}
#wrap{display:flex;flex-direction:column;height:100%}
#bar{padding:6px 10px;background:#161b22;border-bottom:1px solid #30363d;display:flex;gap:12px;align-items:center}
#bar b{font-weight:500}
#bar input{flex:1;background:#0d1117;border:1px solid #30363d;color:#c9d1d9;padding:4px 8px;border-radius:6px;font:inherit}
#v{flex:1;object-fit:contain;width:100%;min-height:0;background:#000;cursor:crosshair}
#tip{color:#8b949e}
</style>
<div id=wrap>
  <div id=bar><b>AgentDesk</b><span id=tip>点画面=点击 · 直接打字=输入 · Enter/Tab 等特殊键用下方</span>
    <input id=tx placeholder="输入文字后回车（支持中文）" autofocus>
  </div>
  <img id=v>
</div>
<script>
const v=document.getElementById('v'),tx=document.getElementById('tx'),tip=document.getElementById('tip');
const TK='%TOKEN%';
function send(q){return fetch('/in?'+q+'&t='+TK).then(r=>r.text()).then(t=>{tip.textContent=t.trim()}).catch(e=>{tip.textContent=''+e})}
v.addEventListener('click',e=>{
  const w=v.naturalWidth,h=v.naturalHeight;
  const x=Math.round(e.offsetX*w/v.clientWidth), y=Math.round(e.offsetY*h/v.clientHeight);
  send('c=click&x='+x+'&y='+y+'&w='+w+'&h='+h);
});
tx.addEventListener('keydown',e=>{
  if(e.key==='Enter'){const s=tx.value;if(s){send('c=type&s='+encodeURIComponent(s));tx.value='';}e.preventDefault();return}
  const m={Tab:'tab',Backspace:'back',Escape:'esc',ArrowUp:'up',ArrowDown:'down',ArrowLeft:'left',ArrowRight:'right'};
  if(m[e.key]){send('c=key&k='+m[e.key]);e.preventDefault()}
});
v.addEventListener('keydown',e=>{if(e.key.length===1){send('c=type&s='+encodeURIComponent(e.key));e.preventDefault()}});
v.tabIndex=0;
v.src='/stream?t='+TK;
</script>"#;


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_decode_chinese() {
        assert_eq!(percent_decode("%E4%B8%AD%E6%96%87"), "中文");
        assert_eq!(percent_decode("a+b"), "a b");
    }

    #[test]
    fn get_q_basic() {
        assert_eq!(get_q("c=click&x=12&y=34", "x"), Some("12".into()));
        assert_eq!(get_q("c=click", "z"), None);
    }
}
