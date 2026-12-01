//! 每任务一块独立 X 显示（Xvfb）。
//!
//! 这对应 Windows 侧的 `CreateDesktop`：隔离单位从"同一窗口站下的另一块桌面"
//! 变成"另一个 X server 实例"。差别不小、对我们是好事：
//!   - 输入队列天然隔离：每块显示有自己的指针和自己的一套设备状态，
//!     `XTEST` 注入只作用于连到这块钱上的程序，用户的 :0 完全不受影响；
//!   - 不需要"干净线程 + SetThreadDesktop"这种绕法；
//!   - 代价是每块显示多一个进程（~10MB RSS），拿内存换隔离度。
//!
//! 用 `-noreset` 是必须的：默认的 reset 行为会在最后一个客户端断开时
//! 把整块显示重置，窗口全没。`-nolisten tcp` 保证不对外开端口。

use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use crate::util::log;

static NEXT_NUM: AtomicU32 = AtomicU32::new(90);

// PR_SET_PDEATHSIG：父进程一死，内核给子进程发指定信号。
// 没有它的话，agentdesk 被 SIGKILL/SIGTERM 干掉时，Xvfb 和桌面里的程序会全部留成孤儿
// （实测：pkill 掉主进程后残留 7 个 Xvfb，还占着显示号）。
// 这就是 Windows 侧 Job Object 的 Linux 对应物——同样的坑，两边都要堵。
const PR_SET_PDEATHSIG: i32 = 1;
const SIGKILL: i32 = 9;

extern "C" {
    fn prctl(option: i32, arg2: usize, arg3: usize, arg4: usize, arg5: usize) -> i32;
    fn getppid() -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
}

/// 给整个进程组发信号（pgid 就是组长的 pid）。
pub fn kill_group(pid: u32, sig: i32) {
    unsafe {
        kill(-(pid as i32), sig);
    }
}

/// 在 fork 之后、exec 之前跑：把"父死子亡"挂上，并补一个竞态检查
/// （fork 到 prctl 之间父进程可能已经死了，那时 PDEATHSIG 不会再触发）。
pub fn die_with_parent(cmd: &mut Command) {
    // 每个子进程独占一个进程组：Chromium 会再起一堆 renderer/GPU 子进程，
    // 只杀直接 child 会留下几十个孤儿（实测清出来 31 个 msedge）。
    // 收尾时对 -pgid 发信号就能整组带走，等价于 Windows 的 Job Object。
    cmd.process_group(0);
    unsafe {
        cmd.pre_exec(|| {
            prctl(PR_SET_PDEATHSIG, SIGKILL as usize, 0, 0, 0);
            if getppid() == 1 {
                // 已经被 init 收养，说明父进程在 fork 后就没了
                std::process::exit(1);
            }
            Ok(())
        });
    }
}

pub struct Desk {
    pub num: u32,
    pub name: String,
    pub size: (u32, u32),
    child: Child,
}

impl Desk {
    /// 在 90..160 里找第一个空闲的显示号；占用判定看锁文件与 socket 是否都在。
    fn alloc_num() -> Option<u32> {
        for _ in 0..70 {
            let n = NEXT_NUM.fetch_add(1, Ordering::Relaxed);
            if n >= 160 {
                NEXT_NUM.store(90, Ordering::Relaxed);
                continue;
            }
            let lock = PathBuf::from(format!("/tmp/.X{n}-lock"));
            let sock = PathBuf::from(format!("/tmp/.X11-unix/X{n}"));
            if !lock.exists() && !sock.exists() {
                return Some(n);
            }
            // 有残留：能连上才是真被占；连不上就是上次被强杀留下的空壳（socket 文件还在，
            // 但服务端早没了）。这种壳不清掉的话，显示号会一个个被吃掉。
            if sock.exists() {
                match std::os::unix::net::UnixStream::connect(&sock) {
                    Ok(_) => continue,
                    Err(_) => {
                        let _ = std::fs::remove_file(&sock);
                        let _ = std::fs::remove_file(&lock);
                        log(&format!("[xvfb] 清掉 :{n} 的残留 socket（上次被强杀留下的）"));
                        return Some(n);
                    }
                }
            }
        }
        None
    }

    /// 找 Xvfb 可执行文件：环境变量 → PATH → 几个常见路径。
    /// 找不到就把话说明白（要装什么），不要静默失败。
    fn find_binary() -> Result<PathBuf, String> {
        if let Ok(v) = std::env::var("AGENTDESK_XVFB") {
            if !v.is_empty() {
                let p = PathBuf::from(&v);
                if p.exists() {
                    return Ok(p);
                }
                return Err(format!("AGENTDESK_XVFB 指向的路径不存在：{v}"));
            }
        }
        if let Ok(paths) = std::env::var("PATH") {
            for d in paths.split(':') {
                let p = PathBuf::from(d).join("Xvfb");
                if p.exists() {
                    return Ok(p);
                }
            }
        }
        for p in [
            "/usr/bin/Xvfb",
            "/usr/local/bin/Xvfb",
            "/usr/lib/xvfb/Xvfb",
            "/usr/libexec/Xvfb",
        ] {
            let p = PathBuf::from(p);
            if p.exists() {
                return Ok(p);
            }
        }
        Err("找不到 Xvfb。装一个：sudo apt install xvfb（Debian/Ubuntu）、\
             sudo dnf install xorg-x11-server-Xvfb（Fedora）、\
             sudo pacman -S xorg-server-xvfb（Arch）。\
             也可以用 AGENTDESK_XVFB 指定绝对路径。"
            .into())
    }

    pub fn start(w: u32, h: u32) -> Result<Desk, String> {
        let bin = Self::find_binary()?;
        let num = Self::alloc_num().ok_or_else(|| "没有空闲的 X 显示号（90..160 全被占）".to_string())?;
        let name = format!(":{num}");
        log(&format!("[xvfb] 启动 {name} ({w}x{h}) ← {}", bin.display()));

        let mut cmd = Command::new(&bin);
        die_with_parent(&mut cmd);
        let child = cmd
            .arg(&name)
            .arg("-screen")
            .arg("0")
            .arg(format!("{w}x{h}x24"))
            .arg("-nolisten")
            .arg("tcp")
            .arg("-noreset")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("起不来 Xvfb（{}）：{e}", bin.display()))?;

        let mut desk = Desk { num, name, size: (w, h), child };

        // 等 socket 出现 + 能连上，最多 5s。连得上才算真的就绪。
        let t0 = Instant::now();
        loop {
            if t0.elapsed() > Duration::from_secs(5) {
                let err = desk.take_stderr();
                let _ = desk.child.kill();
                return Err(format!("Xvfb {} 5s 内没就绪。stderr: {err}", desk.name));
            }
            if PathBuf::from(format!("/tmp/.X11-unix/X{num}")).exists() {
                match x11rb::connect(Some(&desk.name)) {
                    Ok(_) => break,
                    Err(_) => {}
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        log(&format!(
            "[xvfb] {} 就绪（{}ms）",
            desk.name,
            t0.elapsed().as_millis()
        ));
        Ok(desk)
    }

    fn take_stderr(&mut self) -> String {
        use std::io::Read;
        let mut s = String::new();
        if let Some(e) = self.child.stderr.as_mut() {
            let _ = e.read_to_string(&mut s);
        }
        s.trim().to_string()
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        // 先礼后兵：SIGKILL 会让 Xvfb 来不及清锁文件，残留的 .X{n}-lock
        // 会把显示号永久占掉（下次 alloc_num 就跳过它）。这里自己补清理。
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(format!("/tmp/.X{}-lock", self.num));
        let _ = std::fs::remove_file(format!("/tmp/.X11-unix/X{}", self.num));
        log(&format!("[xvfb] {} 已回收", self.name));
    }
}
