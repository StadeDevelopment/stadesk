#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod commands;
mod config;
mod error;
mod host;
#[cfg(any(windows, target_os = "linux", test))]
mod identity_protection;
#[cfg(feature = "lab")]
mod lab;
mod state;
mod update;
mod viewer;

use stadesk_core::AccessGate;
use tauri::{Manager, WindowEvent};

use crate::config::Store;
use crate::state::AppState;

fn startup_target() -> Option<String> {
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        if argument == "--connect" {
            return arguments.next();
        }
        if let Some(value) = argument.strip_prefix("--connect=") {
            return Some(value.to_owned());
        }
    }
    None
}

fn main() {
    let target = startup_target();
    tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(update::UpdateState::default())
        .setup(move |app| {
            #[cfg(not(feature = "lab"))]
            let (store, identity) = {
                let store = Store::new(app.path().app_data_dir()?)?;
                let identity = store.load_or_create_identity()?;
                (store, identity)
            };
            #[cfg(feature = "lab")]
            let (store, identity) = lab::open_store()?;
            let config = store.load_config()?;
            let viewer_pins = store.load_viewer_pins(&identity)?;
            let mut gate = AccessGate::new(config.methods.into())?;
            config.apply_to(&mut gate);
            app.manage(AppState::new(
                store,
                identity,
                config,
                gate,
                target.clone(),
                viewer_pins,
            ));
            tauri::async_runtime::spawn(host::restart(app.handle().clone()));
            #[cfg(not(feature = "lab"))]
            tauri::async_runtime::spawn(update::watch(app.handle().clone()));
            #[cfg(feature = "lab")]
            lab::watch(app.handle())?;
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::Destroyed = event
                && let Some(session_id) = viewer::session_from_label(window.label())
            {
                let app = window.app_handle().clone();
                tauri::async_runtime::spawn(async move {
                    viewer::disconnect_session(&app, session_id).await;
                });
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_overview,
            commands::rotate_one_time_password,
            commands::save_settings,
            commands::set_permanent_password,
            commands::forget_device,
            commands::respond_request,
            commands::take_startup_target,
            update::get_update,
            update::install_update,
            viewer::connect_to,
            viewer::attach_stream,
            viewer::stream_consumed,
            viewer::send_input,
            viewer::request_keyframe,
            viewer::disconnect,
            #[cfg(feature = "lab")]
            lab::lab_report,
        ])
        .run(tauri::generate_context!())
        .expect("StaDesk could not start");
}
