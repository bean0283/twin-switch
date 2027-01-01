// Learn more about Tauri commands at https://tauri.app/develop/calling-rust/
use tauri::{Manager, WindowEvent};
mod commands;
pub mod selfcheck;
mod update_service;
mod window_state;
#[cfg(target_os = "macos")]
mod instance_lock;

/// 托盘图标 hover 时的提示。
///
/// ⚠️ 只在这里出现一次 —— 想改文案改这一处，别去别处再抄一遍。
const TRAY_TOOLTIP: &str = "TwinSwitch —— 左键单击打开，右键菜单";

/// 把主窗口显示出来并聚焦 —— **托盘所有入口的唯一出口**。
///
/// ⚠️⚠️ 三个入口（右键菜单「显示主窗口」/ 左键单击 / 左键双击）**都**必须调它：
///   ① 只 `show()` 不够 —— 窗口如果先前是最小化的，`show()` 之后仍是最小化状态，
///      用户看着「打开了但没反应」，所以要 `unminimize`；
///   ② `set_focus` 保证它真的跑到前台，而不是在别的窗口后面闪一下。
fn focus_main_window(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

/// 右下角托盘：关闭窗口时隐藏到托盘（不退出），托盘菜单可恢复 / 真正退出。
///
/// ⚠️⚠️ **「打开程序」在托盘上有三个入口，必须全部接上，行为完全一致**：
///   ① 右键菜单「显示主窗口」；② 左键单击；③ 左键双击。
///
/// **T67**：原先只接了 ①，左键那两个入口**压根没人处理** ⇒ 用户「双击打不开，
/// 只能右键」。注意 `show_menu_on_left_click(false)` 的语义**只是「左键不弹菜单」**，
/// 它**不会**替我们把窗口显示出来 —— 关掉菜单等于把左键空出来，还得自己填行为。
fn build_tray(app: &tauri::AppHandle) -> tauri::Result<()> {
    use tauri::menu::{Menu, MenuItem};
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    let show = MenuItem::with_id(app, "show", "显示主窗口", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &quit])?;
    let tray = TrayIconBuilder::new()
        .icon(app.default_window_icon().expect("缺省窗口图标").clone())
        // 用户「不知道图标怎么打开」时，hover 提示就是最省事的引导
        .tooltip(TRAY_TOOLTIP)
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => focus_main_window(app),
            "quit" => {
                // 切换 / 收尾 / 回滚进行中：同样不允许退出（与窗口关闭拦截一致），
                // 把主窗口叫回来并让界面提示「切换进行中」。
                if wb_switch_core::modules::workbuddy_switch::switch_in_progress() {
                    focus_main_window(app);
                    use tauri::Emitter;
                    let _ = app.emit("workbuddy-switch-close-blocked", ());
                } else {
                    app.exit(0);
                }
            }
            _ => {}
        })
        // ⚠️ 左键必须接 —— 不接的话单击/双击都是「点了没反应」（T67 的成因）
        .on_tray_icon_event(|tray, event| match event {
            // Windows 上双击的消息序列是 `Click` → `DoubleClick` → `Click`
            // （tray-icon 把 `WM_LBUTTONUP` 映射成 Click、`WM_LBUTTONDBLCLK` 映射成
            // DoubleClick）⇒ 其实只接 Click 就已经覆盖双击了。
            // 这里仍**显式**接住 DoubleClick，是为了让意图留在代码里：
            // 将来谁要改成「单击切前台、双击干别的」，一眼能看见双击早被管着。
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
            | TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } => focus_main_window(tray.app_handle()),
            _ => {}
        })
        .build(app)?;
    // 保持托盘存活：TrayIcon 被 drop 会从系统托盘消失
    app.manage(tray);
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // ⚠️ 数据目录搬迁必须在**任何东西打开数据库之前**、也在单实例插件之前完成。
    //
    // 改名前的目录是 `~/.trae-switch-cn`（老用户机器上压着几个 GB：解密库、回收站、
    // 导入备份）。这里做的是**同盘 `rename`**，元数据操作，2 GB 也是瞬时的。
    // 失败则本次运行退回旧目录（不复制、不删除），下次启动自动重试。
    //
    // 放在这里的额外理由：`Builder::build()` 里单实例插件命中已有实例会直接
    // `std::process::exit(0)`，那种情况下什么活都不该干 —— 更别说搬目录。
    let (store_dir, migration_note) = wb_switch_core::modules::config::ensure_store_dir_ready();
    eprintln!("[startup] 数据目录: {}", store_dir.display());
    if let Some(note) = migration_note {
        eprintln!("[startup] 数据目录提示:\n{note}");
    }

    let mut builder = tauri::Builder::default();

    // 单实例互斥必须最先注册：`Builder::build()` 按注册顺序 initialize_plugins，
    // 插件 setup 命中已有实例会直接 `std::process::exit(0)`，因此第二个进程在
    // 建主窗口之前就已退出；这里把既有窗口弹出到前台。
    #[cfg(desktop)]
    {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            // ⚠️ 与托盘三入口走**同一个出口**：原先这里只 `show + set_focus`、
            // 漏了 `unminimize` ⇒ 「应用已最小化时再次双击 exe」同样是「没反应」。
            focus_main_window(app);
        }));
    }

    builder = builder.plugin(tauri_plugin_opener::init());
    // 会话包导入需要选文件：zip 是二进制且可能几十 MB，前端只能拿到内存对象、
    // 拿不到真实路径，所以必须走原生对话框。
    builder = builder.plugin(tauri_plugin_dialog::init());

    // 自动更新：检查 / 下载 / 安装都走 `update_service`，签名校验由插件内部完成。
    // 只注册不自动装 —— 下载完的包暂存在内存里，等用户点「重启并安装」。
    builder = builder.plugin(tauri_plugin_updater::Builder::new().build());

    let app = builder
        .setup(|app| {
            #[cfg(target_os = "macos")]
            instance_lock::acquire_or_exit(app.handle());
            build_tray(app.handle())?;

            // ⭐ 启动体验（减少白屏）：窗口配置里 `visible: false`，等前端挂载后由
            // `app_window_ready` 命令再显示 —— WebView 初始化 + 首屏渲染期间用户
            // 看到的是「什么都没有」，而不是白屏。这里做两件事：
            // ① 恢复上次的窗口几何（隐藏状态下应用，用户看不到挪动过程）；
            // ② 兜底定时器：前端 5 秒内没来报「就绪」（脚本挂了 / 更新页面劫持）
            //    就强制显示，保证窗口永远不会「打了不开」。真挂了的话用户看到
            //    的是 index.html 里的占位/错误页，至少有反馈。
            if let Some(ww) = app.get_webview_window("main") {
                // 状态记忆只关心「窗口本体」，统一走 Window（on_window_event 给的也是它）
                let w = ww.as_ref().window();
                window_state::apply(&w);
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    if let Some(ww) = handle.get_webview_window("main") {
                        let w = ww.as_ref().window();
                        match w.is_visible() {
                            Ok(false) | Err(_) => {
                                let _ = w.show();
                                let _ = w.set_focus();
                                eprintln!("[startup] 前端 5 秒未报就绪，已兜底显示窗口");
                            }
                            Ok(true) => {}
                        }
                    }
                });
            }
            // 后台周期检查：启动 15 秒后首检，此后每 30 分钟一次（多数轮次命中
            // core 的 6 小时缓存，不发网络请求）。
            update_service::spawn_periodic_check(app.handle().clone());
            // 模型目录：**后台空闲时自动刷新并落盘**（启动 20 秒后首跑，此后每 6 小时）。
            // 用户不点「重新识别」也能保持 models.json 是最新的；失败静默（下次再试）。
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(20)).await;
                let _ = wb_switch_core::modules::gateway_models::discover_and_save().await;
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(6 * 3600)).await;
                    let _ = wb_switch_core::modules::gateway_models::discover_and_save().await;
                }
            });

            // 积分共享网关：**受开关控制**（`~/.twin-switch/gateway.json` 的 enabled）。
            // 关掉时不监听任何端口；绑定失败只记日志，不影响主界面。
            if !wb_switch_core::modules::gateway_server::enabled() {
                eprintln!("[gateway] 积分共享已关闭（设置里可开启），本次不启动网关");
            } else {
            eprintln!(
                "[gateway] 绑定 {}",
                if wb_switch_core::modules::gateway_server::lan_enabled() {
                    "0.0.0.0（局域网共享已开，非本机来源强制 Key）"
                } else {
                    "127.0.0.1（仅本机）"
                }
            );
            tauri::async_runtime::spawn(async move {
                // ⚠️ 用 `serve_with_retry` 而不是 `serve`：自动更新是「装新版 → 拉起新进程 →
                // 旧进程才退出」，这几秒里端口还被旧进程占着。只试一次就放弃的话，
                // 界面会一直显示「未启动」，用户必须再手动重启一次软件（2026-10-30 反馈）。
                if let Err(e) = wb_switch_core::modules::gateway_server::serve_with_retry(
                    wb_switch_core::modules::gateway_keys::GATEWAY_PORT,
                )
                .await
                {
                    eprintln!("[gateway] {e}");
                }
            });
            }
            // 上次「切号时推迟了客户端启动、但没走完收尾」→ 补拉起来。
            // 不做的话，应用崩一次就能把 WorkBuddy 一直晾在关闭状态（用户不一定会想到去开）。
            tauri::async_runtime::spawn(async move {
                match wb_switch_core::modules::workbuddy_switch::resume_pending_restart() {
                    Some(launched) => eprintln!(
                        "[switch] 补拉上次推迟启动的 WorkBuddy：{}",
                        if launched { "已启动" } else { "已在运行或启动失败" }
                    ),
                    None => {}
                }
            });
            // 自动签到：启动 8 秒后问一次「今天还有哪些平台没签」。
            //
            // 为什么要等 8 秒：签到要连三个平台，启动瞬间和客户端探测、模型刷新
            // 挤在一起会互相拖慢；而且用户可能马上就退出（托盘应用常见），
            // 太早反而容易被打断。
            //
            // 只在用户**自己开了**自动签到时才发请求（模块内部先看开关）。
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(8)).await;
                let r = wb_switch_core::modules::auto_checkin::maybe_run("auto").await;
                let ran = r.get("ran").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
                if ran > 0 {
                    eprintln!("[auto-checkin] 本次自动签到执行了 {ran} 个平台");
                }
            });

            // ⭐ 每日定时：进程活着就一直转，**不依赖界面**。
            //
            // 为什么必须有这一条：原来的触发点只有「启动 8 秒后」和「前端签到卡挂载」。
            // 服务器上长期挂着（托盘常驻、没人打开界面）时，第二个时机永远不来，
            // 于是「昨天签过」之后就一直不签了 —— 2026-11-17 用户反馈正是这个：
            // 「一天完全没访问服务器，就漏了当天的签到」。
            //
            // 每 10 分钟问一次够不够准：签到窗口是一整天，晚 10 分钟没有影响；
            // 太密（比如每分钟）会让日志和磁盘写入变得没意义。
            // 是否真的要跑由 `tick_due_now()` 判定（开关 + 今天还差哪些 + 过 6 点），
            // 判据只写在那一个纯函数里。
            tauri::async_runtime::spawn(async move {
                // 间隔默认 10 分钟；排查时可临时改小（如 30 秒）验证这条链路真的在转：
                //   set TWIN_AUTO_CHECKIN_TICK_SECS=30
                // 下限 5 秒，避免误配成 0 把上游打成刷屏。
                let secs = std::env::var("TWIN_AUTO_CHECKIN_TICK_SECS")
                    .ok()
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .filter(|v| *v >= 5)
                    .unwrap_or(10 * 60);
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
                    if !wb_switch_core::modules::auto_checkin::tick_due_now() {
                        continue;
                    }
                    let r = wb_switch_core::modules::auto_checkin::maybe_run("auto-tick").await;
                    let ran = r
                        .get("ran")
                        .and_then(|v| v.as_array())
                        .map(|a| a.len())
                        .unwrap_or(0);
                    if ran > 0 {
                        eprintln!("[auto-checkin] 定时触发：执行了 {ran} 个平台");
                    }
                }
            });
            // ⭐ 积分快照定时采样：趋势图（收支/消耗）的**唯一稳定数据源**。
            //
            // 为什么必须有：Trae / WorkBuddy 都没有官方用量端点，只能靠「隔一段时间记
            // 一笔剩余额度、用相邻两笔做差」。如果只在用户打开页面时才记，
            // 采样点会稀到只剩「每日重置」，看起来只有收入、没有支出
            // （2026-11-17 用户反馈「消耗了却看不到、Trae 完全没数据、Qoder 也不对」）。
            //
            // 默认 60 分钟：一天 24 个点足够画出「今天消耗了多少」，
            // 又不会让上游觉得被刷（每次只是查一次额度，不是签到）。
            // 排查时可 `TWIN_CREDIT_SNAPSHOT_SECS=120` 加速验证（下限 60 秒）。
            tauri::async_runtime::spawn(async move {
                let secs = std::env::var("TWIN_CREDIT_SNAPSHOT_SECS")
                    .ok()
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .filter(|v| *v >= 60)
                    .unwrap_or(60 * 60);
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
                    // Trae：全部客户端扫一遍（内部有缓存窗口，force 只为跳过它）。
                    if let Err(e) = commands::trae_credits_query(None, Some(true)).await {
                        eprintln!("[credit-snapshot] Trae 查询失败：{e}");
                    }
                    // WorkBuddy：所有账号一遍。
                    let wb = commands::workbuddy_credits_query(Some(true)).await;
                    if wb.get("ok").and_then(|v| v.as_bool()) == Some(false) {
                        eprintln!("[credit-snapshot] WorkBuddy 查询失败：{}", wb.get("error").cloned().unwrap_or_default());
                    }
                    // Qoder：没有「批量刷新」命令，逐账号只读查一次额度（失败不影响其它账号）。
                    for region in [
                        wb_switch_core::modules::qoder_realm::QoderRegion::Cn,
                        wb_switch_core::modules::qoder_realm::QoderRegion::Global,
                    ] {
                        let Ok(accounts) = wb_switch_core::modules::qoder_accounts::list(region) else {
                            continue;
                        };
                        for acc in accounts {
                            if let Err(e) = wb_switch_core::modules::qoder_api::refresh_account(&acc).await {
                                eprintln!("[credit-snapshot] Qoder {} 查询失败：{e}", acc.label());
                            }
                        }
                    }
                }
            });
            // ⭐ WorkBuddy 令牌代次同步：客户端登录态里的令牌是加密信封，客户端每次
            // 刷新只更新登录态文件；本工具账号库若停在旧一代 refresh_token，后续任何
            // 一次刷新都会被上游判「令牌复用」并吊销整个令牌族（2026-12-29 事故）。
            // 首次启动延迟 5 分钟（等客户端启动自刷落盘）；之后分钟级轮询登录态文件
            // 变更签名（mtime+大小），一变就只读抄一次最新代，每小时再做一次兜底；
            // 只读客户端文件、只升不降、不写客户端、不消耗 refresh_token。
            // 排查时可 `TWIN_WB_TOKEN_SYNC_DELAY_SECS=5`、`TWIN_WB_TOKEN_SYNC_SECS=60`
            //（兜底间隔）、`TWIN_WB_TOKEN_SYNC_POLL_SECS=5`（轮询间隔）加速。
            tauri::async_runtime::spawn(async move {
                let delay = std::env::var("TWIN_WB_TOKEN_SYNC_DELAY_SECS")
                    .ok()
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .filter(|v| *v >= 5)
                    .unwrap_or(5 * 60);
                let interval = std::env::var("TWIN_WB_TOKEN_SYNC_SECS")
                    .ok()
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .filter(|v| *v >= 5)
                    .unwrap_or(60 * 60);
                let poll = std::env::var("TWIN_WB_TOKEN_SYNC_POLL_SECS")
                    .ok()
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .filter(|v| *v >= 5)
                    .unwrap_or(60);
                tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
                let mut last_sig = wb_switch_core::modules::workbuddy_at_rest::login_file_signature();
                let mut last_full = std::time::Instant::now();
                let mut first = true;
                loop {
                    let sig = wb_switch_core::modules::workbuddy_at_rest::login_file_signature();
                    let changed = sig != last_sig;
                    let due_fallback =
                        last_full.elapsed() >= std::time::Duration::from_secs(interval);
                    if first || changed || due_fallback {
                        first = false;
                        last_sig = sig;
                        last_full = std::time::Instant::now();
                        let r = wb_switch_core::modules::workbuddy_at_rest::sync_current_login_to_vault().await;
                        if r.get("ok").and_then(|v| v.as_bool()) == Some(false) {
                            eprintln!(
                                "[wb-token-sync] 同步失败：{}",
                                r.get("error").or_else(|| r.get("reason")).cloned().unwrap_or_default()
                            );
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(poll)).await;
                }
            });
            Ok(())
        })
        // 点窗口关闭按钮：先记窗口几何（用户感知的「退出」时刻），再隐藏到托盘
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                // 切换 / 收尾 / 回滚进行中：**连隐藏都不做**，直接拦下并通知界面
                // 提示「切换进行中」。此时登录态已改写、会话同步或客户端拉起还没
                // 完成，关窗（隐藏到托盘）会让用户以为切换被中断，托盘也没有进度可看。
                if wb_switch_core::modules::workbuddy_switch::switch_in_progress() {
                    api.prevent_close();
                    use tauri::Emitter;
                    let _ = window.emit("workbuddy-switch-close-blocked", ());
                    return;
                }
                window_state::save(window);
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::qoder_regions,
            commands::qoder_account_token,
            commands::qoder_account_token_refresh,
            commands::qoder_token_refresh,
            commands::qoder_account_rename,
            commands::qoder_account_switch,
            commands::qoder_accounts_export,
            commands::qoder_import_preview,
            commands::qoder_import_apply,
            commands::qoder_checkin_all,
            commands::qoder_sessions_list,
            commands::qoder_session_detail,
            commands::qoder_sessions_counts,
            commands::qoder_session_search,
            commands::qoder_cleanup_scan,
            commands::qoder_cleanup_empty_trash,
            commands::qoder_cleanup_run,
            commands::qoder_home_summary,
            commands::qoder_client_status,
            commands::qoder_client_launch,
            commands::qoder_account_set_cosy,
            // Qoder 机器身份（跨机器迁移：能签到的那台导出、签不了的那台导入）
            commands::qoder_machine_status,
            commands::qoder_machine_export,
            commands::qoder_machine_import,
            commands::qoder_session_update_message,
            commands::qoder_session_delete_message,
            commands::qoder_session_rename,
            commands::trae_traces_scan,
            commands::trae_traces_purge,
            commands::qoder_session_pack_export,
            commands::qoder_session_pack_preview,
            commands::qoder_session_pack_import,
            commands::qoder_session_delete,
            commands::qoder_session_delete_many,
            commands::qoder_session_duplicate,
            commands::qoder_import_local,
            commands::qoder_login_start,
            commands::qoder_login_poll,
            commands::qoder_login_cancel,
            commands::qoder_accounts_list,
            commands::qoder_account_add,
            commands::qoder_account_remove,
            commands::qoder_account_restore,
            commands::qoder_account_set_token,
            commands::qoder_account_refresh,
            commands::qoder_accounts_refresh_all,
            commands::qoder_credit_history,
            commands::qoder_exe_from_running,
            commands::trae_export_pack,
            commands::workbuddy_export_pack,
            commands::gateway_status,
            commands::gateway_guide_selftest,
            commands::qinglong_config_get,
            commands::qinglong_config_set,
            commands::qinglong_status,
            commands::qinglong_submit_token,
            commands::qinglong_submit_env,
            commands::gateway_set_enabled,
            commands::gateway_live_stats,
            commands::cache_hit_stats,
            commands::sessions_overview,
            commands::gateway_set_lan,
            commands::gateway_pool,
            commands::gateway_pool_set_open,
            commands::gateway_priority_get,
            commands::gateway_priority_set,
            commands::gateway_routing,
            commands::gateway_routing_set,
            commands::gateway_preview,
            commands::gateway_keys_list,
            commands::gateway_key_create,
            commands::gateway_key_revoke,
            commands::gateway_key_restore,
            commands::gateway_key_delete,
            commands::gateway_key_set_quota,
            commands::gateway_key_reset_usage,
            commands::gateway_key_import,
            commands::gateway_pricing,
            commands::gateway_models_discover,
            commands::gateway_model_labels,
            commands::gateway_models_selected,
            commands::gateway_models_save,
            commands::gateway_models_get,
            commands::gateway_models_catalog,
            commands::gateway_models_add_user,
            commands::gateway_models_remove_user,
            commands::gateway_models_remove_local,
            commands::gateway_models_sync_remote,
            commands::gateway_models_set,
            commands::gateway_upstreams_get,
            commands::gateway_upstreams_set,
            commands::relaunch_app,
            commands::app_window_ready,
            commands::log_error,
            commands::get_error_log_path,
            commands::store_dir_info,
            commands::reveal_error_log,
            commands::reveal_path,
            commands::trae_export_dir,
            commands::trae_list_clients,
            commands::trae_client_usage_reset,
            commands::trae_account_overview,
            commands::trae_refresh_profile,
            commands::trae_credits_cached,
            commands::trae_credits_query,
            commands::trae_credits_one,
            commands::checkin_run,
            commands::workbuddy_growth_tasks,
            commands::workbuddy_growth_run,
            commands::auto_checkin_state,
            commands::auto_checkin_set,
            commands::auto_checkin_maybe_run,
            commands::trae_identify_live,
            commands::trae_backup_account,
            commands::trae_switch_to,
            commands::trae_rollback_to,
            commands::trae_remove_account,
            commands::trae_rename_account,
            commands::trae_export_account,
            commands::trae_import_account,
            commands::trae_account_add_token,
            commands::trae_vault_adopt_merged,
            commands::trae_account_token,
            commands::trae_account_token_refresh,
            commands::trae_saved_key,
            commands::trae_scan_and_decrypt,
            commands::trae_decrypt_with_saved_key,
            commands::trae_decrypted_status,
            commands::trae_ensure_decrypted,
            commands::trae_cleanup_working_files,
            commands::trae_list_sessions,
            commands::trae_session_detail,
            commands::trae_search_messages,
            commands::trae_session_edit_doc,
            commands::trae_session_turns,
            commands::trae_session_edit_targets,
            commands::trae_session_edit_new_ids,
            commands::trae_session_edit_validate,
            commands::trae_session_edit_save,
            commands::trae_session_edit_cell,
            commands::trae_export_session,
            commands::trae_export_all,
            commands::trae_import_candidates,
            commands::trae_import_inspect,
            commands::trae_import_run,
            // 会话包（跨机器迁移）
            commands::trae_session_pack_export,
            commands::trae_session_pack_preview,
            commands::trae_session_pack_import,
            commands::wb_session_pack_export,
            commands::wb_session_pack_preview,
            commands::wb_session_pack_import,
            commands::trae_find_misaligned_projects,
            commands::trae_heal_session_projects,
            commands::trae_heal_project_uid,
            commands::trae_session_links_preview,
            commands::trae_session_links_overview,
            commands::trae_session_copy_multi,
            commands::trae_session_link_all,
            commands::trae_session_link_existing,
            commands::trae_session_link_all_preview,
            commands::trae_session_group_candidates,
            commands::trae_session_group_link_session,
            commands::trae_session_unlink_members,
            commands::trae_normalize_link_store,
            commands::trae_switch_session_plan,
            commands::trae_reset_login_preview,
            commands::trae_reset_login_state,
            commands::trae_session_unlink,
            commands::trae_session_unlink_member,
            commands::trae_session_sync_group,
            commands::trae_session_sync_groups,
            commands::trae_session_links_diverged,
            commands::trae_workbuddy_list,
            commands::trae_workbuddy_preview,
            commands::trae_workbuddy_import,
            commands::trae_wb_export_target,
            commands::trae_wb_export_sessions,
            commands::trae_wb_export_preview,
            commands::trae_wb_export_run,
            commands::trae_wb_cleanup_scan,
            commands::trae_wb_cleanup_purge,
            commands::trae_wb_cleanup_empty_trash,
            commands::settings_get,
            commands::settings_set,
            commands::diag_log_status,
            commands::diag_log_tail,
            commands::diag_log_clear,
            commands::diag_log_open,
            commands::trae_exe_from_running,
            commands::workbuddy_exe_from_running,
            commands::trae_cleanup_scan,
            commands::trae_cleanup_purge,
            commands::trae_cleanup_empty_trash,
            commands::trae_backup_inspect,
            commands::trae_backup_restore,
            commands::trae_delete_info,
            commands::trae_delete_session,
            commands::trae_delete_sessions,
            commands::trae_handoff_preview,
            commands::trae_handoff_write,
            commands::trae_oauth_start,
            commands::trae_oauth_status,
            commands::trae_oauth_stop,
            commands::trae_oauth_pending,
            commands::trae_oauth_manual,
            commands::trae_oauth_open_url,
            commands::trae_oauth_browsers,
            commands::trae_import_local_login,
            commands::trae_import_all_local_logins,
            commands::trae_client_status,
            commands::trae_client_launch,
            // WorkBuddy 账号管理（国内版）
            commands::workbuddy_account_list,
            commands::workbuddy_client_status,
            commands::workbuddy_client_launch,
            commands::workbuddy_account_add_token,
            commands::workbuddy_switch_precheck,
            commands::workbuddy_switch_to,
            commands::workbuddy_automations_merge_duplicates,
            commands::workbuddy_switch_finish,
            commands::workbuddy_session_group_compare,
            commands::workbuddy_switch_session_plan,
            commands::workbuddy_rollback,
            commands::workbuddy_import_local,
            commands::data_paths_get,
            commands::data_paths_set,
            commands::trae_move_decrypted,
            commands::trae_official_usage,
            commands::workbuddy_official_usage,
            commands::workbuddy_data_root_get,
            commands::workbuddy_data_root_set,
            commands::workbuddy_import_reference_accounts,
            commands::workbuddy_remove_account,
            commands::workbuddy_rename_account,
            commands::workbuddy_export_accounts,
            commands::workbuddy_preview_import,
            commands::workbuddy_import_accounts,
            commands::workbuddy_oauth_start,
            commands::workbuddy_oauth_poll,
            commands::workbuddy_oauth_stop,
            commands::workbuddy_open_url,
            commands::workbuddy_session_list_by_account,
            commands::workbuddy_session_list,
            commands::workbuddy_session_detail,
            commands::backup_export_all,
            commands::backup_import_all,
            commands::workbuddy_session_search,
            commands::workbuddy_session_search_estimate,
            commands::workbuddy_session_search_start,
            commands::workbuddy_session_search_progress,
            commands::workbuddy_session_search_cancel,
            commands::workbuddy_session_export_md,
            commands::workbuddy_session_delete,
            commands::workbuddy_session_copy_preview,
            commands::workbuddy_session_copy,
            commands::workbuddy_session_copy_multi,
            commands::workbuddy_session_link_all,
            commands::workbuddy_session_link_existing,
            commands::workbuddy_session_link_all_preview,
            commands::workbuddy_session_links_preview,
            commands::workbuddy_session_groups,
            commands::workbuddy_session_group_detail,
            commands::workbuddy_session_group_detail_forced,
            commands::workbuddy_session_unlink_members,
            commands::workbuddy_session_group_candidates,
            commands::workbuddy_session_group_unify,
            commands::workbuddy_session_group_link_account,
            commands::workbuddy_session_group_link_session,
            commands::workbuddy_session_unlink,
            commands::workbuddy_session_edge_sync_dbs,
            // T46 · S4：WorkBuddy 会话编辑器
            commands::workbuddy_session_edit_doc,
            commands::workbuddy_session_edit_lines,
            commands::workbuddy_session_edit_targets,
            commands::workbuddy_session_edit_validate,
            commands::workbuddy_session_edit_save,
            // 首页总览 + WorkBuddy 积分
            commands::app_overview_snapshot,
            commands::app_overview_cached,
            commands::app_overview_save_reclaim,
            commands::workbuddy_credits_accounts,
            commands::workbuddy_credits_cached,
            commands::workbuddy_credits_query,
            commands::workbuddy_credits_one,
            commands::net_repair_status,
            commands::net_repair_attempt,
            commands::workbuddy_account_token,
            commands::workbuddy_account_token_refresh,
            // 自动更新
            commands::update_state,
            commands::update_check,
            commands::update_download,
            commands::update_restart,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    // 真正退出前再存一次窗口几何：托盘「退出」/ relaunch / 系统注销都走这里。
    // CloseRequested 只覆盖「点关闭按钮」，窗口一直开着直接退时靠这一处兜底。
    app.run(|_app_handle, event| {
        if let tauri::RunEvent::ExitRequested { .. } = event {
            if let Some(ww) = _app_handle.get_webview_window("main") {
                window_state::save(&ww.as_ref().window());
            }
        }
    });
}
