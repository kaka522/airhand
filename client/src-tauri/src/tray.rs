//! 系统托盘：图标 + 右键菜单（被控端的服务器状态、控制码、打开控制台、开机自动启动 / 登录时自动启动（macOS、
//! Windows 仅为当前用户安装）、结束远程后锁屏、不自动睡眠（macOS）、远程控制时暂停隔空投送（macOS）、更新、语言、退出）。
//! 被控端一直运行，打开控制台也不停：菜单和图标显示的总是被控端的状态（控制台自己显示它和服务器的连接）。

use std::sync::OnceLock;

use tauri::image::Image;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Wry};

use crate::i18n::{self, Lang};
use crate::status::{AppStatus, ServiceStatus};
use crate::update::{Channel, UpdateProblem, UpdateState, UpdateStatus};
use airhand_link::{Problem, ServerState};

const TRAY_ID: &str = "airhand";
static ICON_PNG: &[u8] = include_bytes!("../icons/tray.png");

fn icon_online() -> Image<'static> {
    static IMG: OnceLock<Image<'static>> = OnceLock::new();
    IMG.get_or_init(|| Image::from_bytes(ICON_PNG).expect("tray icon").to_owned())
        .clone()
}

/// 未连接时使用灰色图标（运行时由彩色图标去色生成，不需要额外资源文件）。
fn icon_offline() -> Image<'static> {
    static IMG: OnceLock<Image<'static>> = OnceLock::new();
    IMG.get_or_init(|| {
        let src = icon_online();
        let mut rgba = src.rgba().to_vec();
        for px in rgba.as_chunks_mut::<4>().0 {
            let l = (px[0] as u32 * 30 + px[1] as u32 * 59 + px[2] as u32 * 11) / 100;
            let l = (l * 3 / 4 + 40).min(255) as u8;
            px[0] = l;
            px[1] = l;
            px[2] = l;
            px[3] = (px[3] as u32 * 85 / 100) as u8;
        }
        Image::new_owned(rgba, src.width(), src.height())
    })
    .clone()
}

/// 能否显示托盘图标。
///
/// Linux 的托盘图标依赖 AppIndicator 库（运行时动态加载），没有安装时 tray-icon 会直接 panic
/// （发布版 panic 即退出），所以先检查一下：没有的话不显示托盘，被控端照常工作，控制码写在日志里。
pub fn available() -> bool {
    #[cfg(target_os = "linux")]
    {
        let names = [
            c"libayatana-appindicator3.so.1",
            c"libappindicator3.so.1",
            c"libayatana-appindicator3.so",
            c"libappindicator3.so",
        ];
        let found = names.iter().any(|n| unsafe {
            let h = libc::dlopen(n.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
            if !h.is_null() {
                libc::dlclose(h);
            }
            !h.is_null()
        });
        if !found {
            tracing::warn!(
                "AppIndicator library not found, can't show the tray icon (install libayatana-appindicator3-1); the control code is logged below"
            );
        }
        found
    }
    #[cfg(not(target_os = "linux"))]
    true
}

pub fn create(app: &AppHandle) -> tauri::Result<TrayIcon> {
    let st = AppStatus::default();
    let builder = TrayIconBuilder::with_id(TRAY_ID);
    // Linux 的 AppIndicator 只接受图标文件：放到单独的临时目录里，退出时整个删掉
    #[cfg(target_os = "linux")]
    let builder = builder.temp_dir_path(crate::ephemeral::process_dir().join("tray"));
    builder
        .icon(icon_offline())
        .tooltip("Airhand")
        .menu(&build_menu(app, &st)?)
        // macOS 保留左键菜单；Windows 用左键双击打开控制台。
        .show_menu_on_left_click(cfg!(target_os = "macos"))
        .on_menu_event(|app, event| crate::on_menu(app, event.id().as_ref()))
        .on_tray_icon_event(|tray, event| {
            // macOS 上左键弹出的是菜单（菜单里有"打开控制台"），不再另外打开控制台
            if cfg!(target_os = "macos") {
                return;
            }
            match event {
                #[cfg(windows)]
                TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                } => crate::open_console(tray.app_handle()),
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } => crate::on_tray_left_click(tray.app_handle()),
                _ => {}
            }
        })
        .build(app)
}

/// 拿掉托盘图标（在主线程上调用）：
/// * macOS 卸载时：AppKit 移除图标时会改写 App 自己的偏好设置（清掉图标的位置等），要在删偏好设置之前做，
///   删完之后再移除会留下一个空的偏好设置文件（见 `uninstall::remove_preferences`）；
/// * Windows 仅为当前用户安装的那一份让开时：被控端已经停了，菜单里的控制码、连接状态都不对了
#[cfg(any(target_os = "macos", windows))]
pub fn remove(app: &AppHandle) {
    drop(app.remove_tray_by_id(TRAY_ID));
}

/// 菜单栏程序没有前台窗口，把选目录面板、提示和卸载确认带到用户面前。
#[cfg(target_os = "macos")]
pub fn front_panel(mtm: objc2::MainThreadMarker, window: &objc2_app_kit::NSWindow) {
    #[allow(deprecated)]
    objc2_app_kit::NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
    window.setLevel(objc2_app_kit::NSModalPanelWindowLevel);
}

fn label(app: &AppHandle, text: impl AsRef<str>) -> tauri::Result<MenuItem<Wry>> {
    MenuItem::new(app, text, false, None::<&str>)
}

fn server_line(server: &ServerState) -> String {
    match server {
        ServerState::Connecting => tr!("服务器：连接中…", "Server: connecting…"),
        ServerState::Connected => tr!("服务器：已连接 ●", "Server: connected ●"),
        // 只显示原因的种类；详细的技术信息在日志里
        ServerState::Disconnected { reason } => server_problem(reason),
    }
}

fn build_menu(app: &AppHandle, st: &AppStatus) -> tauri::Result<Menu<Wry>> {
    let menu = Menu::new(app)?;
    menu.append(&label(
        app,
        format!("Airhand  v{}", crate::config::VERSION),
    )?)?;
    // 找到了新版本：紧接着版本号，一眼看得到
    update_banner(app, &menu, &st.update)?;
    // Windows 仅为当前用户安装：说明做不到的事（为所有用户安装才行）
    #[cfg(windows)]
    if st.user_autostart.is_some() {
        menu.append(&label(
            app,
            tr!(
                "仅为当前用户安装：不能控制锁屏和 UAC",
                "Installed just for you: no lock screen or UAC control"
            ),
        )?)?;
    }
    menu.append(&PredefinedMenuItem::separator(app)?)?;

    match st.service {
        Some(svc) => service_items(app, &menu, st, svc)?,
        // 被控端在本进程里（macOS、Linux，Windows 仅为当前用户安装、调试构建）：和服务里的一样一直运行，
        // 打开控制台也不停
        None => {
            host_items(app, &menu, st)?;
            menu.append(&PredefinedMenuItem::separator(app)?)?;
            menu.append(&item(app, "console", tr!("打开控制台", "Open console"))?)?;
            #[cfg(windows)]
            if let Some(on) = st.user_autostart {
                menu.append(&CheckMenuItem::with_id(
                    app,
                    "autostart",
                    tr!("登录时自动启动", "Start when you sign in"),
                    true,
                    on,
                    None::<&str>,
                )?)?;
            }
            #[cfg(target_os = "macos")]
            if let Some(s) = st.login_item {
                menu.append(&login_item_entry(app, s)?)?;
            }
        }
    }
    // 被控端的设置：知道现在的设置时才有（被控端启动了；Windows 安装版：连上了服务里的被控端）
    if let Some(on) = st.host.lock_on_end {
        menu.append(&CheckMenuItem::with_id(
            app,
            "lock_on_end",
            tr!("结束远程后锁屏", "Lock screen when remote control ends"),
            true,
            on,
            None::<&str>,
        )?)?;
    }
    // 允许远程终端（见 host::terminal）：同上
    if let Some(on) = st.host.remote_terminal {
        menu.append(&CheckMenuItem::with_id(
            app,
            "remote_terminal",
            tr!("允许远程终端", "Allow remote terminal"),
            true,
            on,
            None::<&str>,
        )?)?;
    }
    // 不自动睡眠（macOS，见 host::power）：同上，只在知道现在的设置时才有
    if let Some(on) = st.host.prevent_sleep {
        menu.append(&CheckMenuItem::with_id(
            app,
            "prevent_sleep",
            tr!("不自动睡眠", "Prevent automatic sleeping"),
            true,
            on,
            None::<&str>,
        )?)?;
    }
    // 发现局域网（默认关）：打开后才在同网段里互相广播、自动选一台当中转，
    // 关着的时候就是普通远程控制，只连配置里的中转服务器
    menu.append(&CheckMenuItem::with_id(
        app,
        "lan_toggle",
        tr!(
            "发现局域网（自动用局域网中转）",
            "Discover LAN (use the local relay)"
        ),
        true,
        crate::config::lan_enabled(),
        None::<&str>,
    )?)?;
    // 远程控制时暂停隔空投送（macOS，见 crate::awdl）：本机被控制、控制别人都算
    #[cfg(target_os = "macos")]
    awdl_items(app, &menu)?;
    #[cfg(target_os = "macos")]
    {
        let (id, title, enabled) = crate::clipfiles::macos::menu_item();
        menu.append(&MenuItem::with_id(app, id, title, enabled, None::<&str>)?)?;
    }
    if st.update.enabled {
        menu.append(&update_menu(app, &st.update)?)?;
    }
    menu.append(&language_menu(app)?)?;
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    // macOS 的 App 没有卸载程序：在这里一次清理干净（见 crate::uninstall）。直接运行可执行文件（开发时）不提供
    #[cfg(target_os = "macos")]
    if crate::login_item::bundle().is_some() {
        menu.append(&item(
            app,
            "uninstall",
            tr!("卸载 Airhand…", "Uninstall Airhand…"),
        )?)?;
    }
    menu.append(&item(app, "quit", tr!("退出", "Quit"))?)?;
    Ok(menu)
}

/// Windows 安装版：被控端在系统服务里一直运行，控制台随时可以打开
fn service_items(
    app: &AppHandle,
    menu: &Menu<Wry>,
    st: &AppStatus,
    svc: ServiceStatus,
) -> tauri::Result<()> {
    if svc.connected {
        host_items(app, menu, st)?;
    } else if !svc.running {
        menu.append(&label(
            app,
            tr!("被控端服务：未运行", "Host service: not running"),
        )?)?;
        menu.append(&item(
            app,
            "start_service",
            tr!("启动被控端服务", "Start the host service"),
        )?)?;
    } else if svc.elsewhere {
        menu.append(&label(
            app,
            tr!(
                "被控端在屏幕前的另一个用户那里运行",
                "The host runs for the other user at the screen"
            ),
        )?)?;
    } else {
        menu.append(&label(
            app,
            tr!("被控端服务：正在启动…", "Host service: starting…"),
        )?)?;
    }
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    menu.append(&item(app, "console", tr!("打开控制台", "Open console"))?)?;
    menu.append(&CheckMenuItem::with_id(
        app,
        "autostart",
        tr!("开机自动启动", "Start with Windows"),
        svc.connected,
        svc.autostart,
        None::<&str>,
    )?)?;
    Ok(())
}

/// macOS：登录时自动启动（见 [`crate::login_item`]）。不在"应用程序"文件夹里时不能点，说明怎么做；
/// 要在系统设置里允许时，点一下打开系统设置
#[cfg(target_os = "macos")]
fn login_item_entry(
    app: &AppHandle,
    s: crate::login_item::State,
) -> tauri::Result<CheckMenuItem<Wry>> {
    use crate::login_item::State;
    let text = match s {
        State::NotInstalled => tr!(
            "登录时自动启动（先把 Airhand 拖进“应用程序”文件夹）",
            "Open at login (move Airhand to the Applications folder first)"
        ),
        State::NeedsApproval => tr!(
            "登录时自动启动（要在系统设置里允许，点击打开）",
            "Open at login (allow it in System Settings, click to open)"
        ),
        State::On | State::Off => tr!("登录时自动启动", "Open at login"),
    };
    CheckMenuItem::with_id(
        app,
        "autostart",
        text,
        s != State::NotInstalled,
        s == State::On,
        None::<&str>,
    )
}

/// macOS：远程控制时暂停隔空投送（见 [`crate::awdl`]）。打开着的话下面再说现在怎么样：暂停着，
/// 或者没做成（助手没有了、旧了、连不上，点一下重新安装）
#[cfg(target_os = "macos")]
fn awdl_items(app: &AppHandle, menu: &Menu<Wry>) -> tauri::Result<()> {
    use crate::awdl::Installed;
    let v = crate::awdl::view();
    menu.append(&CheckMenuItem::with_id(
        app,
        "pause_awdl",
        tr!(
            "远程控制时暂停隔空投送（Wi-Fi 更流畅）",
            "Pause AirDrop during remote control (smoother Wi-Fi)"
        ),
        !v.busy,
        v.enabled,
        None::<&str>,
    )?)?;
    if v.busy {
        menu.append(&label(
            app,
            tr!(
                "    正在安装组件（在弹出的对话框里输入管理员密码）…",
                "    Installing the helper (enter an administrator password in the dialog)…"
            ),
        )?)?;
        return Ok(());
    }
    if !v.enabled {
        return Ok(());
    }
    let repair = match (v.installed, &v.error) {
        (Installed::No, _) => Some(tr!(
            "⚠ 暂停隔空投送的组件不见了（点击重新安装）",
            "⚠ The helper that pauses AirDrop is missing (click to reinstall)"
        )),
        (Installed::Outdated, _) => Some(tr!(
            "⚠ 暂停隔空投送的组件要更新（点击更新）",
            "⚠ The helper that pauses AirDrop needs an update (click to update)"
        )),
        (Installed::Yes, Some(_)) => Some(tr!(
            "⚠ 没能暂停隔空投送（点击重新安装组件）",
            "⚠ Couldn't pause AirDrop (click to reinstall the helper)"
        )),
        (Installed::Yes, None) => None,
    };
    if let Some(text) = repair {
        menu.append(&item(app, "repair_awdl", text)?)?;
    } else if v.paused {
        menu.append(&label(
            app,
            tr!(
                "    隔空投送已暂停，远程控制结束后恢复",
                "    AirDrop is paused until the remote control ends"
            ),
        )?)?;
    }
    Ok(())
}

/// 被控端：服务器状态、控制码、正在控制本机的控制端
fn host_items(app: &AppHandle, menu: &Menu<Wry>, st: &AppStatus) -> tauri::Result<()> {
    menu.append(&label(app, server_line(&st.host.server))?)?;
    {
        #[cfg(target_os = "macos")]
        permission_items(app, menu)?;
        #[cfg(windows)]
        windows_to_go_items(app, menu)?;
        if let (ServerState::Connected, Some(code)) = (&st.host.server, st.host.code) {
            let code = airhand_proto::format_code(code);
            menu.append(&label(app, tr!("控制码：{code}", "Control code: {code}"))?)?;
            menu.append(&item(
                app,
                "copy_code",
                tr!("复制控制码", "Copy control code"),
            )?)?;
            menu.append(&item(
                app,
                "new_code",
                tr!(
                    "更换控制码（旧码立即失效，配对也全部作废）",
                    "Change control code (old code stops working, all pairings are revoked)"
                ),
            )?)?;
            pairing_items(app, menu, st)?;
        }
        if !st.host.controllers.is_empty() {
            menu.append(&PredefinedMenuItem::separator(app)?)?;
            menu.append(&label(
                app,
                format!("⚠ {}", controlled_by(st.host.controllers.len())),
            )?)?;
            for c in st.host.controllers.iter().take(5) {
                let name = if c.peer.name.is_empty() {
                    tr!("未知设备", "Unknown device")
                } else {
                    c.peer.name.clone()
                };
                // 开的是远程终端（不看画面）
                let name = if c.terminal {
                    tr!("{name}（终端）", "{name} (terminal)")
                } else {
                    name
                };
                // 安全码：控制端显示的是同一个，两边的人可以对一下（见 airhand_proto::handshake）
                let line = match &c.safety {
                    Some(s) => tr!(
                        "    {name} ({ip}) · 安全码 {s}",
                        "    {name} ({ip}) · safety code {s}",
                        ip = c.peer.ip
                    ),
                    None => format!("    {name} ({})", c.peer.ip),
                };
                menu.append(&label(app, line)?)?;
            }
            menu.append(&item(
                app,
                "kick_all",
                tr!("断开所有控制端", "Disconnect all controllers"),
            )?)?;
        }
    }
    Ok(())
}

/// 配对（见 [`crate::host::gate`]）：配对码，暂停了的话提示换一个；配对过的控制端可以全部忘掉。
/// 还不知道配对码（托盘还没连上服务里的被控端）时什么也不显示
fn pairing_items(app: &AppHandle, menu: &Menu<Wry>, st: &AppStatus) -> tauri::Result<()> {
    let Some(pairing) = &st.host.pairing else {
        return Ok(());
    };
    if st.host.pairing_locked {
        menu.append(&item(
            app,
            "new_pairing",
            tr!(
                "⚠ 有人多次输错配对码，配对已暂停（点击换一个配对码）",
                "⚠ Pairing paused after too many wrong codes (click for a new pairing code)"
            ),
        )?)?;
    } else {
        let p = format!("{} {}", &pairing[..3], &pairing[3..]);
        menu.append(&label(
            app,
            tr!(
                "配对码：{p}（第一次连接本机时要输入）",
                "Pairing code: {p} (needed the first time a controller connects)"
            ),
        )?)?;
        menu.append(&item(
            app,
            "copy_pairing",
            tr!("复制配对码", "Copy pairing code"),
        )?)?;
        menu.append(&item(
            app,
            "new_pairing",
            tr!("更换配对码", "Change pairing code"),
        )?)?;
    }
    if st.host.paired > 0 {
        let n = st.host.paired;
        menu.append(&item(
            app,
            "forget_paired",
            tr!(
                "忘掉已配对的 {n} 个控制端（下次要重新输入配对码）",
                "Forget {n} paired controller(s) (they'll need the pairing code again)"
            ),
        )?)?;
    }
    Ok(())
}

/// macOS：没有授予的权限各占一行，点击打开系统设置里对应的页面。
#[cfg(target_os = "macos")]
fn permission_items(app: &AppHandle, menu: &Menu<Wry>) -> tauri::Result<()> {
    let p = crate::host::macos::permissions();
    if !p.screen {
        menu.append(&item(
            app,
            "perm_screen",
            tr!(
                "⚠ 需要“屏幕与系统录音”权限（点击打开设置）",
                "⚠ Needs Screen & System Audio Recording permission (click to open Settings)"
            ),
        )?)?;
    }
    if !p.input {
        menu.append(&item(
            app,
            "perm_input",
            tr!(
                "⚠ 需要“辅助功能”权限才能操作本机（点击打开设置）",
                "⚠ Needs Accessibility permission to be controlled (click to open Settings)"
            ),
        )?)?;
    }
    if !p.screen || !p.input {
        menu.append(&PredefinedMenuItem::separator(app)?)?;
    }
    Ok(())
}

/// Windows：本机被标记成了 Windows To Go，用不了硬件编码（见 `host::encoder::windows_to_go`，控制端也会提示）。
/// 要改的是系统的注册表、还要重启，Airhand 不替用户改：只说明怎么办
#[cfg(windows)]
fn windows_to_go_items(app: &AppHandle, menu: &Menu<Wry>) -> tauri::Result<()> {
    if !crate::host::encoder::windows_to_go() {
        return Ok(());
    }
    menu.append(&label(
        app,
        tr!(
            "⚠ 本机被标记成了 Windows To Go，用不了硬件编码，远程画面帧率低",
            "⚠ Windows is marked as Windows To Go: no hardware encoding, low frame rate"
        ),
    )?)?;
    menu.append(&label(
        app,
        tr!(
            r"    不是从 U 盘启动的话：把注册表 HKLM\SYSTEM\CurrentControlSet\Control 的 PortableOperatingSystem 改成 0，再重启",
            r"    Not booting from a USB drive? Set PortableOperatingSystem in HKLM\SYSTEM\CurrentControlSet\Control to 0, then restart"
        ),
    )?)?;
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    Ok(())
}

fn item(app: &AppHandle, id: &str, text: String) -> tauri::Result<MenuItem<Wry>> {
    MenuItem::with_id(app, id, text, true, None::<&str>)
}

/// 自动更新（见 [`crate::update`]）：找到了新版本、正在下载 / 安装、没能更新时在菜单最上面说，点一下更新（重试）
fn update_banner(app: &AppHandle, menu: &Menu<Wry>, u: &UpdateStatus) -> tauri::Result<()> {
    if !u.enabled {
        return Ok(());
    }
    match &u.state {
        UpdateState::Available { release } => {
            let v = &release.version;
            let text = if u.can_install {
                tr!(
                    "⬆ 有新版本 v{v}（点击更新）",
                    "⬆ Update to v{v} (click to install)"
                )
            } else {
                tr!(
                    "⬆ 有新版本 v{v}（点击打开下载页面）",
                    "⬆ v{v} is available (click to open the download page)"
                )
            };
            menu.append(&item(app, "update_install", text)?)?;
        }
        UpdateState::Downloading {
            release,
            received,
            total,
        } => {
            let v = &release.version;
            let pct = (received * 100).checked_div(*total).unwrap_or(0).min(100);
            menu.append(&label(
                app,
                tr!("正在下载 v{v}… {pct}%", "Downloading v{v}… {pct}%"),
            )?)?;
        }
        UpdateState::Installing { release } => {
            let v = &release.version;
            menu.append(&label(
                app,
                tr!(
                    "正在安装 v{v}，装好后 Airhand 自动重新打开…",
                    "Installing v{v}, Airhand reopens when it's done…"
                ),
            )?)?;
        }
        UpdateState::Failed {
            problem,
            release: Some(release),
        } => {
            let v = &release.version;
            let why = update_problem(problem);
            // 自己换不了（没有权限、不是用安装包装的）：点了是打开下载页面（见 Updater::install）
            let text = if !u.can_install || *problem == UpdateProblem::NoPermission {
                tr!(
                    "⚠ 没能更新到 v{v}：{why}（点击打开下载页面）",
                    "⚠ Couldn't update to v{v}: {why} (click to open the download page)"
                )
            } else {
                tr!(
                    "⚠ 没能更新到 v{v}：{why}（点击重试）",
                    "⚠ Couldn't update to v{v}: {why} (click to retry)"
                )
            };
            menu.append(&item(app, "update_install", text)?)?;
        }
        _ => {}
    }
    Ok(())
}

/// 更新子菜单：现在的状态、马上检查、更新通道（正式版 / 预发布版）、自动检查、发布页面
fn update_menu(app: &AppHandle, u: &UpdateStatus) -> tauri::Result<Submenu<Wry>> {
    let sub = Submenu::new(app, tr!("更新", "Updates"), true)?;
    let line = match &u.state {
        UpdateState::Checking => Some(tr!("正在检查更新…", "Checking for updates…")),
        UpdateState::UpToDate => Some(tr!(
            "已是最新版本（v{v}）",
            "Airhand is up to date (v{v})",
            v = u.current
        )),
        UpdateState::Available { release } => Some(tr!(
            "有新版本 v{v}",
            "v{v} is available",
            v = release.version
        )),
        UpdateState::Failed {
            problem,
            release: None,
        } => {
            let why = update_problem(problem);
            Some(tr!(
                "⚠ 没能检查更新：{why}",
                "⚠ Couldn't check for updates: {why}"
            ))
        }
        _ => None,
    };
    if let Some(line) = line {
        sub.append(&label(app, line)?)?;
    }
    sub.append(&MenuItem::with_id(
        app,
        "update_check",
        tr!("立即检查更新", "Check for updates now"),
        !u.state.busy(),
        None::<&str>,
    )?)?;
    if u.state.release().is_some() {
        sub.append(&item(
            app,
            "update_page",
            tr!("查看更新说明", "See what's new"),
        )?)?;
    }
    sub.append(&PredefinedMenuItem::separator(app)?)?;
    sub.append(&label(app, tr!("更新通道", "Update channel"))?)?;
    sub.append(&CheckMenuItem::with_id(
        app,
        "update_stable",
        tr!("正式版（推荐）", "Stable (recommended)"),
        true,
        u.channel == Channel::Stable,
        None::<&str>,
    )?)?;
    sub.append(&CheckMenuItem::with_id(
        app,
        "update_prerelease",
        tr!(
            "预发布版（抢先体验新功能，可能不稳定）",
            "Pre-release (new features sooner, may be unstable)"
        ),
        true,
        u.channel == Channel::Prerelease,
        None::<&str>,
    )?)?;
    sub.append(&PredefinedMenuItem::separator(app)?)?;
    sub.append(&CheckMenuItem::with_id(
        app,
        "update_auto",
        tr!("自动检查更新", "Check for updates automatically"),
        true,
        u.auto_check,
        None::<&str>,
    )?)?;
    Ok(sub)
}

/// 为什么没能更新（详细的技术信息在日志里）
fn update_problem(p: &UpdateProblem) -> String {
    match p {
        UpdateProblem::Network { .. } => tr!("连不上 GitHub", "can't reach GitHub"),
        UpdateProblem::Corrupted => tr!("下载的文件校验不对", "the download failed verification"),
        UpdateProblem::Declined => tr!("没有得到允许", "permission wasn't granted"),
        UpdateProblem::NoPermission => tr!(
            "没有权限替换 Airhand，请用管理员账户更新或手动下载",
            "no permission to replace Airhand, update from an administrator account or download it manually"
        ),
        UpdateProblem::Install { .. } => tr!("安装失败", "installation failed"),
    }
}

/// 语言子菜单。标题中英并列，看不懂当前语言的人也能找到；选项各用自己的语言书写。
fn language_menu(app: &AppHandle) -> tauri::Result<Submenu<Wry>> {
    let cur = i18n::current();
    let title = if cur == Lang::Zh {
        "语言 / Language"
    } else {
        "Language / 语言"
    };
    let zh = CheckMenuItem::with_id(
        app,
        "lang_zh",
        "简体中文",
        true,
        cur == Lang::Zh,
        None::<&str>,
    )?;
    let en = CheckMenuItem::with_id(
        app,
        "lang_en",
        "English",
        true,
        cur == Lang::En,
        None::<&str>,
    )?;
    Submenu::with_items(app, title, true, &[&zh, &en])
}

fn server_problem(p: &Problem) -> String {
    match p {
        Problem::ServerUnreachable { .. } => tr!("服务器：无法连接", "Server: can't connect"),
        Problem::CertMismatch => tr!("服务器：证书指纹不匹配", "Server: certificate mismatch"),
        Problem::Incompatible { server, client } if server > client => {
            tr!(
                "服务器：版本不兼容，请更新 Airhand",
                "Server: incompatible, please update Airhand"
            )
        }
        Problem::Incompatible { .. } => tr!(
            "服务器：版本不兼容，请更新服务器",
            "Server: incompatible, please update the server"
        ),
        _ => tr!("服务器：连接已断开", "Server: disconnected"),
    }
}

fn controlled_by(n: usize) -> String {
    match n {
        1 => tr!("正在被 1 个控制端控制", "Being controlled by 1 controller"),
        _ => tr!(
            "正在被 {n} 个控制端控制",
            "Being controlled by {n} controllers"
        ),
    }
}

pub fn refresh(app: &AppHandle, st: &AppStatus) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else {
        return;
    };
    if let Ok(menu) = build_menu(app, st) {
        let _ = tray.set_menu(Some(menu));
    }
    // Windows 安装版：没连上服务里的被控端时，被控端的状态没有意义
    let host_known = st.service.is_none_or(|s| s.connected);
    let online = host_known && st.host.server == ServerState::Connected;
    let _ = tray.set_icon(Some(if online {
        icon_online()
    } else {
        icon_offline()
    }));
    let code_line = |code: u32| {
        let code = airhand_proto::format_code(code);
        tr!("控制码 {code}", "Control code {code}")
    };
    let controllers = st.host.controllers.len();
    let tip = match (&st.host.server, st.host.code) {
        _ if !host_known => match st.service {
            Some(s) if s.running => tr!("Airhand · 被控端", "Airhand · Host"),
            _ => tr!(
                "Airhand · 被控端服务未运行",
                "Airhand · Host service not running"
            ),
        },
        (ServerState::Connected, Some(code)) if controllers > 0 => {
            format!(
                "Airhand · {}\n{}",
                controlled_by(controllers),
                code_line(code)
            )
        }
        (ServerState::Connected, Some(code)) => {
            format!("Airhand · {}\n{}", tr!("被控端", "Host"), code_line(code))
        }
        (ServerState::Connected, None) => tr!("Airhand · 被控端", "Airhand · Host"),
        (ServerState::Connecting, _) => tr!(
            "Airhand · 正在连接服务器…",
            "Airhand · Connecting to server…"
        ),
        (ServerState::Disconnected { .. }, _) => tr!(
            "Airhand · 未连接服务器",
            "Airhand · Not connected to server"
        ),
    };
    // 找到了新版本：鼠标停在图标上就看得到
    let tip = match &st.update.state {
        UpdateState::Available { release } if st.update.enabled => {
            let v = &release.version;
            format!("{tip}\n{}", tr!("有新版本 v{v}", "Update available: v{v}"))
        }
        _ => tip,
    };
    let _ = tray.set_tooltip(Some(tip));
}
