//! 窗口状态记忆：退出时保存几何（尺寸 / 位置 / 最大化），下次启动恢复。
//!
//! 存储：`~/.twin-switch/window-state.json`（走 `config::atomic_write`，临时文件
//! + rename，进程中途被杀也不会留下半个 JSON）。
//!
//! 保存时机（两处，都在 lib.rs 接线）：
//! ① `CloseRequested` —— 点关闭按钮隐藏到托盘前（这是用户感知的「关窗口」）；
//! ② `RunEvent::ExitRequested` —— 真正退出前（托盘「退出」/ 系统关机注销）。
//! 进程崩溃时最多丢「上次隐藏以来」的几何变化，可接受。
//!
//! 边界情况：
//! - 首次启动：文件不存在 → 什么都不做，用 tauri.conf.json 的默认几何；
//! - 数据损坏（半截 JSON / 版本不符 / 字段越界）：解析失败一律返回 None，
//!   忽略保存值走默认几何，下次成功保存即覆盖坏文件；
//! - 异常退出：同上，坏文件不致命；
//! - 最大化：只记 `maximized` 标记，尺寸/位置不落盘（拿不到「还原后」的正常
//!   几何，写最大化尺寸会把窗口永久钉死在最大形态）；
//! - 最小化：位置不落盘（Windows 把最小化窗口放在 -32000，记下来下次就找不到
//!   窗口了），尺寸照记，恢复为普通态；
//! - 显示器拓扑变化（拔了外接屏 / 改了 DPI）：恢复时把位置**钳制**回当前
//!   可见监视器内，保证窗口一定在屏幕上看得到。

use serde_json::{json, Value};
use std::path::PathBuf;

use wb_switch_core::modules::config;

/// 状态文件版本：结构不兼容时直接作废旧数据（走默认几何）。
const STATE_VERSION: u32 = 1;

fn state_file() -> PathBuf {
    config::store_dir().join("window-state.json")
}

/// 从磁盘读上次保存的窗口状态。任何异常（缺文件 / 损坏 / 字段非法）都返回 None。
fn load() -> Option<Value> {
    parse_state(&std::fs::read_to_string(state_file()).ok()?)
}

/// 解析 + 校验：版本不符 / 半截 JSON 一律 None（拆成纯函数便于测试，
/// 不用拿用户真实的状态文件开刀）。
fn parse_state(text: &str) -> Option<Value> {
    let v: Value = serde_json::from_str(text).ok()?;
    // 版本不符 = 旧结构，直接作废
    if v.get("version")?.as_u64()? != STATE_VERSION as u64 {
        return None;
    }
    Some(v)
}

/// 读取整数指针字段：缺失 / 非数字 / 越界都归 None（部分保存是允许的）。
fn opt_i64(v: &Value, key: &str, lo: i64, hi: i64) -> Option<i32> {
    let n = v.get(key)?.as_i64()?;
    (n >= lo && n <= hi).then_some(n as i32)
}

/// 应用保存的几何。只在窗口**显示之前**调用（setup 阶段），用户看不到挪动过程。
pub fn apply(window: &tauri::Window) {
    let Some(v) = load() else { return };

    if v.get("maximized").and_then(|b| b.as_bool()) == Some(true) {
        let _ = window.maximize();
        return;
    }

    // 尺寸：物理像素。窗口管理器会按 conf 里的 minWidth/minHeight 再兜一道底，
    // 这里只挡垃圾数据（< 200×100 或离谱大值）。
    if let (Some(w), Some(h)) = (opt_i64(&v, "width", 200, 20000), opt_i64(&v, "height", 100, 20000)) {
        let _ = window.set_size(tauri::PhysicalSize::new(w as u32, h as u32));
    }

    // 位置：必须先有尺寸才能做监视器钳制（拿不到就用默认尺寸近似）。
    if let (Some(x), Some(y)) = (opt_i64(&v, "x", -100000, 100000), opt_i64(&v, "y", -100000, 100000)) {
        let (w, h) = match window.inner_size() {
            Ok(s) => (s.width as i32, s.height as i32),
            Err(_) => (1000, 720),
        };
        if let Ok(monitors) = window.available_monitors() {
            let rects: Vec<(i32, i32, i32, i32)> = monitors_to_rects(&monitors);
            if let Some((nx, ny)) = clamp_position(x, y, w, h, &rects) {
                let _ = window.set_position(tauri::PhysicalPosition::new(nx, ny));
            }
        }
    }
}

fn monitors_to_rects(monitors: &[tauri::Monitor]) -> Vec<(i32, i32, i32, i32)> {
    monitors
        .iter()
        .map(|m| {
            let p = m.position();
            let s = m.size();
            (p.x, p.y, s.width as i32, s.height as i32)
        })
        .collect()
}

/// 把 `(x, y)` 钳回**当前真实存在**的显示器里：
/// 先挑与保存矩形相交面积最大的监视器（拔外接屏时窗口自动回到还插着的那块），
/// 再把窗口整体压进该监视器范围。入参是 `(x, y, w, h)` 矩形数组，便于纯函数测试。
fn clamp_position(
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    rects: &[(i32, i32, i32, i32)],
) -> Option<(i32, i32)> {
    if rects.is_empty() {
        return None;
    }

    // 相交面积最大的监视器为落点；全不相交时退回第一块。
    let mut best = 0usize;
    let mut best_area: i64 = 0;
    for (i, &(mx, my, mw, mh)) in rects.iter().enumerate() {
        let ix = (x + w).min(mx + mw) - x.max(mx);
        let iy = (y + h).min(my + mh) - y.max(my);
        let area = (ix.max(0) as i64) * (iy.max(0) as i64);
        if area > best_area {
            best_area = area;
            best = i;
        }
    }
    let (mx, my, mw, mh) = rects[best];

    let cw = w.min(mw);
    let ch = h.min(mh);
    let nx = x.clamp(mx, mx + mw - cw);
    let ny = y.clamp(my, my + mh - ch);
    Some((nx, ny))
}

/// 采集当前几何并落盘。**任何失败都静默**：状态记忆是锦上添花，不该在退出
/// 路径上冒错误打断正常流程。
pub fn save(window: &tauri::Window) {
    let maximized = window.is_maximized().unwrap_or(false);
    let minimized = window.is_minimized().unwrap_or(false);

    let mut width = None;
    let mut height = None;
    let mut x = None;
    let mut y = None;

    if !maximized {
        if let Ok(s) = window.inner_size() {
            let (w, h) = (s.width as i64, s.height as i64);
            // 越界数据不落盘（半渲染瞬间可能拿到 0）
            if (200..=20000).contains(&w) {
                width = Some(w);
            }
            if (100..=20000).contains(&h) {
                height = Some(h);
            }
        }
        // 最小化时 outer_position 是 -32000 一类的幻影坐标，不能记。
        if !minimized {
            if let Ok(p) = window.outer_position() {
                (x, y) = (Some(p.x as i64), Some(p.y as i64));
            }
        }
    }

    let payload = json!({
        "version": STATE_VERSION,
        "width": width,
        "height": height,
        "x": x,
        "y": y,
        "maximized": maximized,
        "savedAt": config::now_ms(),
    });
    let text = match serde_json::to_string(&payload) {
        Ok(t) => t,
        Err(_) => return,
    };
    let _ = config::atomic_write(&state_file(), &text);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opt_i64_rejects_missing_and_out_of_range() {
        let v = json!({"a": 500, "b": 1, "c": "x", "d": 99999});
        assert_eq!(opt_i64(&v, "a", 200, 20000), Some(500));
        assert_eq!(opt_i64(&v, "b", 200, 20000), None, "低于下限应拒绝");
        assert_eq!(opt_i64(&v, "c", 200, 20000), None, "非数字应拒绝");
        assert_eq!(opt_i64(&v, "d", 200, 20000), None, "高于上限应拒绝");
        assert_eq!(opt_i64(&v, "missing", 200, 20000), None);
    }

    #[test]
    fn version_mismatch_invalidates_state() {
        // 版本不符必须作废（旧结构数据）
        assert_eq!(parse_state(r#"{"version":99,"maximized":true}"#), None);
        // 损坏 JSON（半截写入）必须作废
        assert_eq!(parse_state(r#"{"version":1,"wid"#), None);
        // 空文件 / 非法内容必须作废
        assert_eq!(parse_state(""), None);
        assert_eq!(parse_state("not json at all"), None);
        // 合法数据正常通过
        let ok = parse_state(r#"{"version":1,"width":1000,"height":720,"maximized":false}"#);
        assert!(ok.is_some(), "合法数据必须能读回");
        // 首次启动 = 无文件，read_to_string 返回 Err → load 为 None（由 parse 路径保证）
    }

    #[test]
    fn clamp_pulls_window_back_into_monitor() {
        // 1920×1080 主屏 + 右侧 2560×1440 副屏
        let rects = vec![(0, 0, 1920, 1080), (1920, 0, 2560, 1440)];
        // 正常位置（在主屏内）不动
        assert_eq!(clamp_position(100, 100, 1000, 720, &rects), Some((100, 100)));
        // 在副屏内的正常位置不动
        assert_eq!(clamp_position(3000, 500, 1000, 720, &rects), Some((3000, 500)));
        // 幻影坐标（最小化残留 -32000）拉回显示器内
        assert_eq!(clamp_position(-32000, -32000, 1000, 720, &rects), Some((0, 0)));
        // 两块屏都不相交 → 退回第一块屏内
        assert_eq!(clamp_position(5000, 5000, 1000, 720, &rects), Some((920, 360)));
        // 超出副屏右边界压回副屏内
        assert_eq!(clamp_position(4200, 500, 1000, 720, &rects), Some((3480, 500)));
        // 拔掉外接屏（副屏坐标已不存在）：落在唯一的主屏内
        let main_only = vec![(0, 0, 1920, 1080)];
        assert_eq!(
            clamp_position(2500, 500, 1000, 720, &main_only),
            Some((920, 360)),
            "副屏消失后窗口必须回到主屏内"
        );
        // 窗口比显示器还大：按显示器尺寸钳制（单屏，无歧义）
        assert_eq!(clamp_position(-100, -100, 4000, 3000, &main_only), Some((0, 0)));
        // 无显示器可用：放弃位置恢复
        assert_eq!(clamp_position(100, 100, 1000, 720, &[]), None);
    }
}
