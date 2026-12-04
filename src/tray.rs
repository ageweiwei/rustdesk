use crate::client::translate;
#[cfg(windows)]
use crate::ipc::Data;
#[cfg(windows)]
use hbb_common::tokio;
use hbb_common::{allow_err, log};
use base::config::keys;
use std::sync::{Arc, Mutex};
#[cfg(windows)]
use std::time::Duration;

/// The event loop wakes every 100ms, so 20 wakes is roughly two seconds.
const HIDE_TRAY_QUERY_TICKS: u32 = 20;

/// Is a `hide-*` switch on?
///
/// `hide-tray` and `hide-stop-service` are built-in (custom-client) options
/// upstream, so a plain build has no way to reach either: writing them to the
/// config is a no-op because nothing reads the ordinary option stores.
/// Consulting the user-local option as well is what makes the settings page
/// checkboxes work. `from_file` skips this process' cache, which is stale by
/// definition once another process (the UI) has written the option.
///
/// Three states, because an unset option is not the same as a declined one: a
/// stored value decides, and only a never-written one falls through to the
/// default compiled into this build.
fn hide_option_on(key: &str, from_file: bool) -> bool {
    if crate::ui_interface::get_builtin_option(key) == "Y" {
        return true;
    }
    let value = if from_file {
        hbb_common::config::LocalConfig::get_option_from_file(key)
    } else {
        hbb_common::config::LocalConfig::get_option(key)
    };
    let mut build_default = false;
    if key == keys::OPTION_HIDE_TRAY {
        build_default = crate::common::DEFAULT_HIDE_TRAY;
    } else if key == keys::OPTION_HIDE_STOP_SERVICE {
        build_default = crate::common::DEFAULT_HIDE_STOP_SERVICE;
    }
    match value.as_str() {
        "Y" => true,
        "N" => false,
        _ => build_default,
    }
}

/// Whether the tray icon must stay out of the notification area.
fn hide_tray() -> bool {
    hide_option_on(keys::OPTION_HIDE_TRAY, false)
}

/// Same question, answered from disk.
fn hide_tray_from_file() -> bool {
    hide_option_on(keys::OPTION_HIDE_TRAY, true)
}

/// Whether the tray menu must drop its `Stop service` entry.
fn hide_stop_service() -> bool {
    hide_option_on(keys::OPTION_HIDE_STOP_SERVICE, false)
}

/// Same question, answered from disk.
fn hide_stop_service_from_file() -> bool {
    hide_option_on(keys::OPTION_HIDE_STOP_SERVICE, true)
}

pub fn start_tray() {
    if hide_tray() {
        #[cfg(not(target_os = "macos"))]
        {
            return;
        }
    }

    #[cfg(target_os = "linux")]
    crate::server::check_zombie();

    allow_err!(make_tray());
}

fn make_tray() -> hbb_common::ResultType<()> {
    // https://github.com/tauri-apps/tray-icon/blob/dev/examples/tao.rs
    use hbb_common::anyhow::Context;
    use tao::event_loop::{ControlFlow, EventLoopBuilder};
    use tray_icon::{
        menu::{Menu, MenuEvent, MenuItem},
        TrayIcon, TrayIconBuilder, TrayIconEvent as TrayEvent,
    };

    // Duplicated tray icons kept piling up through the blind spots of
    // `check_process("--tray", ..)`. https://github.com/rustdesk/rustdesk/issues/15689
    #[cfg(windows)]
    if !crate::platform::windows::try_lock_tray_single_instance() {
        log::info!("Another tray process is already running in this session, exit");
        return Ok(());
    }

    let icon;
    #[cfg(target_os = "macos")]
    {
        icon = include_bytes!("../res/mac-tray-dark-x2.png"); // use as template, so color is not important
    }
    #[cfg(not(target_os = "macos"))]
    {
        icon = include_bytes!("../res/tray-icon.ico");
    }

    let (icon_rgba, icon_width, icon_height) = {
        let image = load_icon_from_asset()
            .unwrap_or(image::load_from_memory(icon).context("Failed to open icon path")?)
            .into_rgba8();
        let (width, height) = image.dimensions();
        let rgba = image.into_raw();
        (rgba, width, height)
    };
    let icon = tray_icon::Icon::from_rgba(icon_rgba, icon_width, icon_height)
        .context("Failed to open icon")?;

    let mut event_loop = EventLoopBuilder::new().build();

    let tray_menu = Menu::new();
    let mut stop_service_hidden = hide_stop_service();
    // The tray icon is only shown when the service is running, so we don't need to check
    // the `stop-service` option here.
    //
    // The item is built either way: hiding it later means re-appending the very
    // same `MenuId`, so the click handler keeps working across a toggle.
    let quit_i = MenuItem::new(translate("Stop service".to_owned()), true, None);
    let open_i = MenuItem::new(translate("Open".to_owned()), true, None);
    if stop_service_hidden {
        tray_menu.append_items(&[&open_i]).ok();
    } else {
        tray_menu.append_items(&[&open_i, &quit_i]).ok();
    }
    let tooltip = |count: usize| {
        if count == 0 {
            format!(
                "{} {}",
                crate::get_app_name(),
                translate("Service is running".to_owned()),
            )
        } else {
            format!(
                "{} - {}\n{}",
                crate::get_app_name(),
                translate("Ready".to_owned()),
                translate("{".to_string() + &format!("{count}") + "} sessions"),
            )
        }
    };
    let mut _tray_icon: Arc<Mutex<Option<TrayIcon>>> = Default::default();
    let mut hide_tray_tick: u32 = 0;
    let mut tray_hidden = false;

    let menu_channel = MenuEvent::receiver();
    let tray_channel = TrayEvent::receiver();
    #[cfg(windows)]
    let (ipc_sender, ipc_receiver) = std::sync::mpsc::channel::<Data>();

    let open_func = move || {
        if cfg!(not(feature = "flutter")) {
            crate::run_me::<&str>(vec![]).ok();
            return;
        }
        #[cfg(target_os = "macos")]
        crate::platform::macos::handle_application_should_open_untitled_file();
        #[cfg(target_os = "windows")]
        {
            // Do not use "start uni link" way, it may not work on some Windows, and pop out error
            // dialog, I found on one user's desktop, but no idea why, Windows is shit.
            // Use `run_me` instead.
            // `allow_multiple_instances` in `flutter/windows/runner/main.cpp` allows only one instance without args.
            crate::run_me::<&str>(vec![]).ok();
        }
        #[cfg(target_os = "linux")]
        {
            // Do not use "xdg-open", it won't read the config.
            if crate::dbus::invoke_new_connection(crate::get_uri_prefix()).is_err() {
                if let Ok(task) = crate::run_me::<&str>(vec![]) {
                    crate::server::CHILD_PROCESS.lock().unwrap().push(task);
                }
            }
        }
    };

    #[cfg(windows)]
    std::thread::spawn(move || {
        start_query_session_count(ipc_sender.clone());
    });
    #[cfg(windows)]
    let mut last_click = std::time::Instant::now();
    #[cfg(target_os = "macos")]
    {
        use tao::platform::macos::EventLoopExtMacOS;
        event_loop.set_activation_policy(tao::platform::macos::ActivationPolicy::Accessory);
    }
    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::WaitUntil(
            std::time::Instant::now() + std::time::Duration::from_millis(100),
        );

        if let tao::event::Event::NewEvents(tao::event::StartCause::Init) = event {
            // for fixing https://github.com/rustdesk/rustdesk/discussions/10210#discussioncomment-14600745
            // so we start tray, but not to show it
            if hide_tray() {
                return;
            }
            // We create the icon once the event loop is actually running
            // to prevent issues like https://github.com/tauri-apps/tray-icon/issues/90
            let mut builder = TrayIconBuilder::new()
                .with_id(crate::get_app_name().to_lowercase())
                .with_menu(Box::new(tray_menu.clone()))
                .with_tooltip(tooltip(0))
                .with_icon(icon.clone());
            #[cfg(target_os = "macos")]
            {
                builder = builder.with_icon_as_template(true);
            }
            #[cfg(target_os = "windows")]
            {
                // Required since tray-icon 0.17
                // Fixes #15215, #15222, #15410
                builder = builder.with_menu_on_left_click(false);
            }
            let tray = builder.build();
            match tray {
                Ok(tray) => _tray_icon = Arc::new(Mutex::new(Some(tray))),
                Err(err) => {
                    log::error!("Failed to create tray icon: {}", err);
                }
            };

            // We have to request a redraw here to have the icon actually show up.
            // Tao only exposes a redraw method on the Window so we use core-foundation directly.
            #[cfg(target_os = "macos")]
            unsafe {
                use core_foundation::runloop::{CFRunLoopGetMain, CFRunLoopWakeUp};

                let rl = CFRunLoopGetMain();
                CFRunLoopWakeUp(rl);
            }
        }

        // The options are owned by the UI process. Follow them here instead of
        // waiting for the next logon or the next incoming connection to relaunch
        // this process.
        hide_tray_tick += 1;
        if hide_tray_tick >= HIDE_TRAY_QUERY_TICKS {
            hide_tray_tick = 0;
            // `Menu` shares one platform menu through `Rc`, so the clone handed
            // to the tray follows what is done to `tray_menu` afterwards.
            let stop_service = hide_stop_service_from_file();
            if stop_service != stop_service_hidden {
                stop_service_hidden = stop_service;
                if stop_service {
                    tray_menu.remove(&quit_i).ok();
                } else {
                    tray_menu.append(&quit_i).ok();
                }
            }
            if let Some(tray) = _tray_icon.lock().unwrap().as_ref() {
                let hidden = hide_tray_from_file();
                if hidden != tray_hidden {
                    allow_err!(tray.set_visible(!hidden));
                    tray_hidden = hidden;
                }
            }
        }

        if let Ok(event) = menu_channel.try_recv() {
            if event.id == quit_i.id() {
                // A click can already be queued by the time the item is removed,
                // and a hidden entry must not be able to stop the service.
                if stop_service_hidden {
                    return;
                }
                /* failed in windows, seems no permission to check system process
                if !crate::check_process("--server", false) {
                    *control_flow = ControlFlow::Exit;
                    return;
                }
                */
                // Remove the icon first: on success `uninstall_service()` ends
                // this process with `std::process::exit`, which skips the
                // destructor that would remove it, leaving a ghost icon behind.
                #[cfg(windows)]
                let _ = _tray_icon
                    .lock()
                    .unwrap()
                    .as_mut()
                    .map(|t| t.set_visible(false));
                if !crate::platform::uninstall_service(false, false) {
                    *control_flow = ControlFlow::Exit;
                }
                // Still alive, so stopping the service failed or was cancelled
                // in the UAC prompt. Show the icon again.
                #[cfg(windows)]
                let _ = _tray_icon
                    .lock()
                    .unwrap()
                    .as_mut()
                    .map(|t| t.set_visible(true));
            } else if event.id == open_i.id() {
                open_func();
            }
        }

        if let Ok(_event) = tray_channel.try_recv() {
            #[cfg(target_os = "windows")]
            match _event {
                TrayEvent::Click {
                    button,
                    button_state,
                    ..
                } => {
                    if button == tray_icon::MouseButton::Left
                        && button_state == tray_icon::MouseButtonState::Up
                    {
                        if last_click.elapsed() < std::time::Duration::from_secs(1) {
                            return;
                        }
                        open_func();
                        last_click = std::time::Instant::now();
                    }
                }
                _ => {}
            }
        }

        #[cfg(windows)]
        if let Ok(data) = ipc_receiver.try_recv() {
            match data {
                Data::ControlledSessionCount(count) => {
                    _tray_icon
                        .lock()
                        .unwrap()
                        .as_mut()
                        .map(|t| t.set_tooltip(Some(tooltip(count))));
                }
                _ => {}
            }
        }
    });
}

#[cfg(windows)]
#[tokio::main(flavor = "current_thread")]
async fn start_query_session_count(sender: std::sync::mpsc::Sender<Data>) {
    let mut last_count = 0;
    loop {
        if let Ok(mut c) = crate::ipc::connect(1000, "").await {
            let mut timer = crate::rustdesk_interval(tokio::time::interval(Duration::from_secs(1)));
            loop {
                tokio::select! {
                    res = c.next() => {
                        match res {
                            Err(err) => {
                                log::error!("ipc connection closed: {}", err);
                                break;
                            }

                            Ok(Some(Data::ControlledSessionCount(count))) => {
                                if count != last_count {
                                    last_count = count;
                                    sender.send(Data::ControlledSessionCount(count)).ok();
                                }
                            }
                            _ => {}
                        }
                    }

                    _ = timer.tick() => {
                        c.send(&Data::ControlledSessionCount(0)).await.ok();
                    }
                }
            }
        }
        hbb_common::sleep(1.).await;
    }
}

fn load_icon_from_asset() -> Option<image::DynamicImage> {
    let Some(path) = std::env::current_exe().map_or(None, |x| x.parent().map(|x| x.to_path_buf()))
    else {
        return None;
    };
    #[cfg(target_os = "macos")]
    let path = path.join("../Frameworks/App.framework/Resources/flutter_assets/assets/icon.png");
    #[cfg(windows)]
    let path = path.join(r"data\flutter_assets\assets\icon.png");
    #[cfg(target_os = "linux")]
    let path = path.join(r"data/flutter_assets/assets/icon.png");
    if path.exists() {
        if let Ok(image) = image::open(path) {
            return Some(image);
        }
    }
    None
}
