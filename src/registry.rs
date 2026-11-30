//! 每任务注册表层（用户态能到哪一步，实测结论都在日志里）。
//!
//! 实测边界（本机 Win11，用户令牌 Medium 完整性、Administrators 为 deny-only）：
//!
//! | 动作 | 需要什么 | 实测结果 |
//! |---|---|---|
//! | `RegSaveKeyW` 生成 hive 文件 | SeBackupPrivilege | 令牌里**根本没有**该特权（err=1300），调用返回 1314 |
//! | `RegLoadAppKeyW` 加载 hive | 无特权 | 需要一份合法 hive；手拼最小 hive 被拒（1009 ERROR_BADDB） |
//! | `RegOverridePredefKey` 重定向 HKCU | 无特权 | 只作用于**本进程**，子进程不继承 |
//!
//! 所以注册表层的可行路线只有三条：
//! 1. 安装期用一次管理员权限生成一份空白 hive 模板，运行期按任务复制 + `RegLoadAppKey`（无特权）；
//! 2. 每个任务用独立 Windows 账户启动（每账户天然一份 NTUSER.DAT，也不需要驱动）；
//! 3. 内核 minifilter 拦 `RegNtPreCreateKeyEx`（要签名驱动，产品化才值得）。
//!
//! 本模块保留第 1 条的机器（建模板、复制加载、写读、覆盖演示）；模板缺失时明确报出来，不静默失败。

use crate::util::log;
use crate::win::*;

pub struct TaskHive {
    pub path: std::path::PathBuf,
    pub key: HKEY,
}

fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// RegSaveKey 需要 SeBackupPrivilege（普通用户令牌里通常没有，必须显式开）
fn enable_privilege(name: &str) -> bool {
    let mut tok: HANDLE = std::ptr::null_mut();
    let rc =
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut tok) };
    if rc == 0 {
        log(&format!("[hive] OpenProcessToken 失败 err={}", unsafe { GetLastError() }));
        return false;
    }
    let mut luid = LUID::default();
    let nm = w(name);
    let rc = unsafe { LookupPrivilegeValueW(std::ptr::null(), nm.as_ptr(), &mut luid) };
    if rc == 0 {
        log(&format!("[hive] LookupPrivilegeValue({name}) 失败 err={}", unsafe { GetLastError() }));
        unsafe { CloseHandle(tok) };
        return false;
    }
    let tp = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Luid: luid,
            Attributes: SE_PRIVILEGE_ENABLED,
        }],
    };
    let rc =
        unsafe { AdjustTokenPrivileges(tok, 0, &tp, 0, std::ptr::null_mut(), std::ptr::null_mut()) };
    let err = unsafe { GetLastError() };
    unsafe { CloseHandle(tok) };
    let ok = rc != 0 && err == 0;
    log(&format!("[hive] 启用特权 {name} ok={ok} err={err}"));
    ok
}

/// 安装期跑一次：从 HKCU 导出一份空白 hive 模板（需要管理员/SeBackupPrivilege）
pub fn seed_template(template: &std::path::Path) -> bool {
    let backup = enable_privilege("SeBackupPrivilege");
    let restore = enable_privilege("SeRestorePrivilege");
    if !backup && !restore {
        log(&format!(
            "[hive] 本令牌拿不到 SeBackupPrivilege（whoami /priv 里没有），无法生成模板 {}",
            template.display()
        ));
        return false;
    }
    if let Some(dir) = template.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::remove_file(template);

    let scratch = w(r"Software\AgentDesk\HiveSeed");
    let mut seed: HKEY = std::ptr::null_mut();
    let mut disp: u32 = 0;
    let rc = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            scratch.as_ptr(),
            0,
            std::ptr::null(),
            0,
            KEY_ALL_ACCESS,
            std::ptr::null_mut(),
            &mut seed,
            &mut disp,
        )
    };
    if rc != 0 {
        log(&format!("[hive] 建种子 key 失败 rc={rc}"));
        return false;
    }
    let p = w(&template.display().to_string());
    let rc = unsafe { RegSaveKeyW(seed, p.as_ptr(), std::ptr::null_mut()) };
    unsafe {
        RegCloseKey(seed);
        RegDeleteKeyW(HKEY_CURRENT_USER, scratch.as_ptr());
    }
    if rc != 0 {
        log(&format!("[hive] RegSaveKey 失败 rc={rc}"));
        return false;
    }
    log(&format!("[hive] 模板已生成 {}", template.display()));
    true
}

/// 运行期：复制模板 → RegLoadAppKey 挂上（**不需要任何特权**）
pub fn load_from_template(template: &std::path::Path, dest: &std::path::Path) -> Option<TaskHive> {
    if !template.exists() {
        log(&format!(
            "[hive] 缺少空白 hive 模板 {} —— 安装期用一次管理员权限生成（见 README 6.6）",
            template.display()
        ));
        return None;
    }
    if let Some(dir) = dest.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(e) = std::fs::copy(template, dest) {
        log(&format!("[hive] 复制模板失败 {e}"));
        return None;
    }
    let p = w(&dest.display().to_string());
    let mut key: HKEY = std::ptr::null_mut();
    let rc = unsafe { RegLoadAppKeyW(p.as_ptr(), &mut key, KEY_ALL_ACCESS, 0, 0) };
    if rc != 0 {
        log(&format!("[hive] RegLoadAppKey 失败 rc={rc} path={}", dest.display()));
        return None;
    }
    log(&format!(
        "[hive] 私有 hive 已挂载 {} key=0x{:x}",
        dest.display(),
        key as usize
    ));
    Some(TaskHive {
        path: dest.to_path_buf(),
        key,
    })
}

pub fn set_str(root: HKEY, sub: &str, name: &str, val: &str) -> bool {
    let sub_w = w(sub);
    let mut k: HKEY = std::ptr::null_mut();
    let mut disp: u32 = 0;
    let rc = unsafe {
        RegCreateKeyExW(
            root,
            sub_w.as_ptr(),
            0,
            std::ptr::null(),
            0,
            KEY_ALL_ACCESS,
            std::ptr::null_mut(),
            &mut k,
            &mut disp,
        )
    };
    if rc != 0 {
        log(&format!("[hive] 建子键失败 rc={rc} sub={sub}"));
        return false;
    }
    let nm = w(name);
    let data: Vec<u16> = val.encode_utf16().collect();
    let bytes = data.len() * 2 + 2;
    let rc = unsafe {
        RegSetValueExW(k, nm.as_ptr(), 0, REG_SZ, data.as_ptr() as *const u8, bytes as u32)
    };
    unsafe { RegCloseKey(k) };
    if rc != 0 {
        log(&format!("[hive] RegSetValueEx 失败 rc={rc}"));
        return false;
    }
    true
}

pub fn get_str(root: HKEY, sub: &str, name: &str) -> Option<String> {
    let sub_w = w(sub);
    let mut k: HKEY = std::ptr::null_mut();
    let rc = unsafe { RegOpenKeyExW(root, sub_w.as_ptr(), 0, KEY_ALL_ACCESS, &mut k) };
    if rc != 0 {
        log(&format!("[hive] 打开子键失败 rc={rc} sub={sub}"));
        return None;
    }
    let nm = w(name);
    let mut ty: u32 = 0;
    let mut len: u32 = 1024;
    let mut buf = vec![0u16; 512];
    let rc = unsafe {
        RegQueryValueExW(
            k,
            nm.as_ptr(),
            std::ptr::null_mut(),
            &mut ty,
            buf.as_mut_ptr() as *mut u8,
            &mut len,
        )
    };
    unsafe { RegCloseKey(k) };
    if rc != 0 {
        log(&format!("[hive] 读值失败 rc={rc}"));
        return None;
    }
    let n = (len as usize / 2).saturating_sub(1);
    Some(String::from_utf16_lossy(&buf[..n.min(buf.len())]))
}

/// 演示 `RegOverridePredefKey`：把本进程的 HKCU 临时指向任务 hive，写完立刻还原。
pub fn override_demo(hive: HKEY, expect: &str) {
    let rc = unsafe { RegOverridePredefKey(HKEY_CURRENT_USER, hive) };
    if rc != 0 {
        log(&format!("[hive] RegOverridePredefKey 失败 rc={rc}"));
        return;
    }
    let ok = set_str(HKEY_CURRENT_USER, r"Software\AgentDeskProbe", "via_override", expect);
    let back = get_str(hive, r"Software\AgentDeskProbe", "via_override");
    let rc = unsafe { RegOverridePredefKey(HKEY_CURRENT_USER, std::ptr::null_mut()) };
    if rc != 0 {
        log(&format!("[hive] 还原 HKCU 失败 rc={rc}（严重！）"));
    }
    log(&format!(
        "[hive] 覆盖演示：走 HKCU 写入={ok} 从任务 hive 读回={:?} 一致={} → 进程内生效、子进程不继承",
        back,
        back.as_deref() == Some(expect)
    ));
}

pub fn close(h: TaskHive) {
    let rc = unsafe { RegCloseKey(h.key) };
    log(&format!(
        "[hive] 已卸载 {} rc={rc} 文件大小={}",
        h.path.display(),
        std::fs::metadata(&h.path).map(|m| m.len()).unwrap_or(0)
    ));
}
