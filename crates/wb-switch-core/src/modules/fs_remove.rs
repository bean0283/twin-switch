//! 删除文件/目录的公共实现：**先清只读 + 短退避重试 + 逐项互不牵连**。
//!
//! 为什么单独拎出来：`workbuddy_cleanup` 与 `trae_cleanup` 都要「删一个条目」这件事，
//! 两边各写一份必然跑偏 —— 2026-10-09 的真事就是同一个应用里两个「清空回收站」行为
//! 不一样：Trae 侧逐项删（不报错），WorkBuddy 侧一句 `remove_dir_all` **整棵树一把梭**，
//! 任何一个条目失败就整体 `Err`，用户拿到「清空回收站失败: 拒绝访问。 (os error 5)」，
//! 而且**一个条目都没删掉**。判据：**同一件事的公共实现只该有一份。**
//!
//! 三条判据（都来自真事）：
//! 1. **逐项**：任何「清空」都指「能删的都删掉」，不是「一次全成、否则全不成」；
//! 2. **重试**：删不动的多数是**瞬时**占用（实时防护扫描刚移入的 GB 级文件、
//!    `purge` 收尾重启的客户端正在重新打开日志目录）；
//! 3. **先清只读**：Windows 上 `FILE_ATTRIBUTE_READONLY` 会让删除直接 access denied
//!    —— 极易被误判成「文件被占用」。

use std::path::Path;
use std::time::Duration;

/// 删一个文件/目录（**不跟随符号链接**）：先清只读，失败则短退避重试。
///
/// 4 次尝试、间隔 150/300/450 ms。真正长期占用的（用户自己开着的编辑器）会一路失败，
/// 由调用方把它记进 `failed` 上报，而不是让整次「清空」报销。
///
/// ⚠️ Windows 上还有第三种「删不掉」，与本函数的重试无关：ACL 里有一条显式的
/// **拒绝删除** ACE（`Deny <当前用户>: Delete, DeleteSubdirectoriesAndFiles`）。
/// 拒绝优先于允许，所以清只读、等占用、重试**全都无效** —— 真机症状是
/// 「清空回收站：已释放 0 B，N 项删不掉，拒绝访问 (os error 5)」，点几次都一样
/// （2026-11-30 实测：4 个条目 / 165 个文件全带这条 ACE）。
/// 处理办法是把这个条目的 ACL 还原成继承权限后再删，见 [`reset_deny_acl`]。
pub(crate) fn remove_tree_with_retry(p: &Path) -> Result<(), String> {
    const ATTEMPTS: u64 = 4;
    let mut last = String::new();
    let mut acl_reset = false;
    for attempt in 0..ATTEMPTS {
        // 上一轮可能已经把内容删掉了（只差目录壳），这里以「真的不存在了」为成功。
        if std::fs::symlink_metadata(p).is_err() {
            return Ok(());
        }
        clear_readonly_recursive(p);
        let is_dir = std::fs::symlink_metadata(p).map(|m| m.is_dir()).unwrap_or(false);
        let r = if is_dir {
            std::fs::remove_dir_all(p)
        } else {
            std::fs::remove_file(p)
        };
        match r {
            Ok(()) => return Ok(()),
            Err(e) => {
                // 权限被拒 ⇒ 先怀疑「拒绝删除」ACE，清一次 ACL 再试（只清这一次，
                // 之后失败就是真的被占用，别每轮都去 fork 一个 icacls）。
                if !acl_reset && e.kind() == std::io::ErrorKind::PermissionDenied {
                    acl_reset = true;
                    reset_deny_acl(p);
                }
                last = e.to_string();
                if attempt + 1 < ATTEMPTS {
                    std::thread::sleep(Duration::from_millis(150 * (attempt + 1)));
                }
            }
        }
    }
    Err(last)
}

/// 把条目的 ACL 还原成**继承权限**（去掉显式的「拒绝删除」ACE），失败静默。
///
/// 为什么用 `icacls /reset` 而不是自己拼安全描述符：`/reset` 的语义正好是
/// 「删掉所有显式 ACE、改回从父目录继承」，比我们手写 DACL 更不容易写错，
/// 而且 `icacls.exe` 在任何 Windows 上都有。作用范围只有传进来的这个条目
/// （回收站里的副本），不会波及别的目录。
///
/// 必须带 `CREATE_NO_WINDOW`：主程序是 GUI，直接 spawn 控制台程序会闪黑框。
#[cfg(windows)]
fn reset_deny_acl(p: &Path) {
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

    // 重解析点（符号链接 / junction）不碰：`/T` 会顺着它把**目标**的 ACL 也改了，
    // 那已经不是「我们自己的回收站副本」了。这类条目删不掉就如实上报。
    if let Ok(md) = std::fs::symlink_metadata(p) {
        if md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return;
        }
    }

    let icacls = std::env::var_os("SystemRoot")
        .map(|root| Path::new(&root).join("System32").join("icacls.exe"))
        .filter(|exe| exe.is_file())
        .unwrap_or_else(|| Path::new("icacls.exe").to_path_buf());
    let _ = std::process::Command::new(icacls)
        .arg(p)
        .arg("/reset")
        .arg("/T")
        .arg("/C")
        .arg("/Q")
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

#[cfg(not(windows))]
fn reset_deny_acl(_p: &Path) {}

/// 递归清掉只读属性（含子项，**不跟随符号链接**）。
///
/// Windows 上只读文件会让 `remove_dir_all` 直接返回 `拒绝访问。 (os error 5)` ——
/// 这正是 2026-10-09 那次报错最容易被误读成「文件被占用」的地方。
pub(crate) fn clear_readonly_recursive(p: &Path) {
    let Ok(md) = std::fs::symlink_metadata(p) else {
        return;
    };
    if md.permissions().readonly() {
        let mut perm = md.permissions();
        perm.set_readonly(false);
        let _ = std::fs::set_permissions(p, perm);
    }
    if md.is_dir() {
        if let Ok(rd) = std::fs::read_dir(p) {
            for e in rd.flatten() {
                clear_readonly_recursive(&e.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        let base = std::env::temp_dir().join(format!("wbcl-fsrm-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn removes_readonly_file() {
        let base = tmp("ro");
        let f = base.join("ro.txt");
        std::fs::write(&f, "x").unwrap();
        let mut perm = std::fs::metadata(&f).unwrap().permissions();
        perm.set_readonly(true);
        std::fs::set_permissions(&f, perm).unwrap();
        // 只读文件的删除必须先清属性，否则 Windows 上直接 access denied
        remove_tree_with_retry(&f).unwrap();
        assert!(!f.exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn removes_dir_tree_and_missing_path_is_ok() {
        let base = tmp("dir");
        let sub = base.join("a").join("b");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("c.txt"), "c").unwrap();
        remove_tree_with_retry(&base.join("a")).unwrap();
        assert!(!base.join("a").exists());
        // 已经不存在的路径 = 目标达成，不是错误（重试路径会反复走到这里）
        remove_tree_with_retry(&base.join("a")).unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 真机回归（2026-11-30）：条目里带显式的「拒绝删除」ACE 时，普通删除与清只读都无效，
    /// 必须先把 ACL 还原成继承才删得掉。
    ///
    /// 这条 ACE 是外部工具加上的（我们自己的代码从不改 ACL）。真机回收站 4 个条目、
    /// 165 个文件全带它（父目录还带 `DeleteSubdirectoriesAndFiles`），于是「清空回收站」
    /// 永远「已释放 0 B，拒绝访问 (os error 5)」。
    ///
    /// ⚠️ ACE 必须**递归**加：只加在顶层目录时，Windows 允许凭父目录的
    /// FILE_DELETE_CHILD 一次性删掉整棵树，测不出问题（第一次就踩了这个坑）。
    #[cfg(windows)]
    #[test]
    fn clears_deny_delete_ace_then_removes() {
        use std::process::Command;

        let base = tmp("deny");
        let item = base.join("20261006-135656");
        let day = item.join("logs").join("2026-09-30");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(day.join("a.log"), "x").unwrap();

        let user = std::env::var("USERDOMAIN")
            .ok()
            .zip(std::env::var("USERNAME").ok())
            .map(|(d, u)| format!("{d}\\{u}"))
            .or_else(|| std::env::var("USERNAME").ok())
            .expect("取不到当前用户名");
        let added = Command::new("icacls")
            .arg(&item)
            .arg("/deny")
            .arg(format!("{user}:(D,DC)"))
            .arg("/T")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !added {
            // 环境不允许改 ACL：这条用例无从验证，跳过（不影响其它平台/其它用例）。
            let _ = std::fs::remove_dir_all(&base);
            return;
        }

        // 前置：普通删除必须失败 —— 否则说明 ACE 没生效，后面的断言等于没验。
        assert!(
            std::fs::remove_dir_all(&item).is_err(),
            "加了拒绝 ACE 还能删掉，前提不成立"
        );
        // 旧实现只清只读，救不回来。
        clear_readonly_recursive(&item);
        assert!(std::fs::remove_dir_all(&item).is_err());

        // 我们的实现要能还原 ACL 再删掉。
        remove_tree_with_retry(&item).expect("还原 ACL 后应能删除");
        assert!(!item.exists());
        let _ = std::fs::remove_dir_all(&base);
    }
}
