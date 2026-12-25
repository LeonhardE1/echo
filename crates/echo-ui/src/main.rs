//! Echo.exe —— 界面进程。按需启动，关闭窗口即退出；只读数据库，设置写 config.toml。
//!
//! 启动顺序：日志 → 单实例 → 配置 / 窗口位置 → 选后端（winit 属性钩子）→ 注册字体 →
//! 创建窗口对象 → 主题 → 各页面 setup → 子类化钩子 → 显示 → 事件循环 → 保存窗口位置。

#![windows_subsystem = "windows"]

mod app;
mod card;
mod clock;
mod file_dialog;
mod fonts;
mod ipc_client;
mod maintenance;
mod pages;
mod placement;
mod protocol;
mod single_instance;
#[cfg(debug_assertions)]
mod snapshot;
mod theme;
mod ui_state;
mod update;
mod window;

use slint::ComponentHandle;

/// slint-build 生成的代码（AppWindow 以及 Theme / Router / Chrome / `<Page>Data` 等全局）。
#[allow(clippy::todo, reason = "生成代码里有 todo!()，不是我们写的")]
mod generated {
    slint::include_modules!();
}
use generated::*;

fn main() {
    clock::init_from_env();

    // 报告出图子进程（S5）：不占单实例锁、不开窗口，用软件渲染器画完 PNG 就退出
    if let Some(code) = pages::report::render::run_if_requested() {
        std::process::exit(code);
    }

    // 开发用的离屏截图（只在 debug 构建里）
    #[cfg(debug_assertions)]
    if let Some(code) = snapshot::run_if_requested() {
        std::process::exit(code);
    }

    // 后台检查更新（daemon 定时启动）：不开窗口，不占单实例锁
    if let Some(code) = update::run_if_requested() {
        std::process::exit(code);
    }

    // 仪式卡片小窗：独立进程，用自己的 Mutex（同一时刻只有一张卡片），不占主窗口的单实例锁
    if let Some(code) = card::run_if_requested() {
        std::process::exit(code);
    }

    if let Ok(dir) = echo_core::paths::logs_dir() {
        echo_core::log::init(&dir, "ui");
    }

    // echo:// 协议激活（Toast 按钮）：snooze 转发给 daemon 后直接退出；open/<page> 跳到对应页
    let uri = protocol::from_args();
    let open_page = match uri {
        Some(echo_core::ipc::uri::EchoUri::Open { ref page }) if protocol::valid_page(page) => {
            Some(page.clone())
        }
        Some(ref u) => {
            if let Some(req) = u.to_request() {
                let pipe = echo_core::ipc::pipe_name_for_current_user();
                if let Err(e) = ipc_client::request(&pipe, &req, ipc_client::DEFAULT_TIMEOUT) {
                    echo_core::log_warn!("转发 {} 失败：{e}", u.to_uri());
                }
                return;
            }
            None
        }
        None => None,
    };

    let Some(_instance) = single_instance::acquire() else {
        if let Some(p) = open_page.as_deref()
            && !protocol::forward_open(p)
        {
            echo_core::log_warn!("转发页面跳转失败");
        }
        single_instance::activate_existing();
        return;
    };

    if let Err(e) = run(open_page.as_deref()) {
        echo_core::log_error!("界面启动失败：{e}");
    }
}

fn run(open_page: Option<&str>) -> Result<(), slint::PlatformError> {
    let ctx = app::AppCtx::load();
    let state_path = ui_state::path();
    let saved = state_path
        .as_deref()
        .map(ui_state::UiState::load)
        .unwrap_or_default();
    let placement = placement::plan(saved.window);

    // 渲染器不在这里指定：winit 后端按编译进来的渲染器依次尝试（FemtoVG 失败自动回退软件渲染），
    // 也可以用环境变量 SLINT_BACKEND=winit-software 强制指定（排查显卡问题时用）。
    slint::BackendSelector::new()
        .with_winit_window_attributes_hook(window::attributes_hook(placement))
        .select()?;

    let family = fonts::register();

    let ui = AppWindow::new()?;
    ui.global::<Theme>().set_font_family(family.into());
    theme::apply(&ui, &ctx.config().appearance);

    {
        let c = ctx.clone();
        ui.global::<Router>()
            .on_navigated(move |page| c.page_shown(page));
    }
    pages::setup_all(&ui, &ctx);

    window::prepare(placement);
    {
        let (weak, c) = (ui.as_weak(), ctx.clone());
        window::attach(&ui, move || {
            if let Some(ui) = weak.upgrade() {
                theme::apply(&ui, &c.config().appearance);
            }
        });
    }

    {
        let path = state_path.clone();
        ui.window().on_close_requested(move || {
            save_window_state(path.as_deref());
            slint::CloseRequestResponse::HideWindow
        });
    }

    protocol::install_receiver(&ui);
    ui.show()?;
    // 由 echo://open/<page> 启动时先跳到那一页；否则首页就是当前页
    match open_page {
        Some(page) if protocol::page_for(page) != Page::Home => protocol::navigate(&ui, page),
        _ => ctx.page_shown(ui.global::<Router>().get_current()),
    }
    let result = slint::run_event_loop();
    ctx.pipe.finish();
    result?;
    echo_core::log_info!("界面退出");
    Ok(())
}

fn save_window_state(path: Option<&std::path::Path>) {
    let (Some(path), Some(ws)) = (path, window::capture_state()) else {
        return;
    };
    let mut state = ui_state::UiState::load(path);
    state.window = Some(ws);
    if let Err(e) = state.save(path) {
        echo_core::log_warn!("保存窗口位置失败：{e}");
    }
}
