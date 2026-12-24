#![allow(dead_code)]

pub mod analysis;
mod audio;
mod commands;
mod config;
mod db;
mod download;
mod external_tools;
mod keychain;
mod metadata;
mod sources;
mod stations;

#[cfg(not(test))]
use audio::AudioEngine;
#[cfg(not(test))]
use commands::external_search::ExternalSearchRuntime;
#[cfg(not(test))]
use commands::settings::ConfigState;
#[cfg(not(test))]
use config::AppConfig;
#[cfg(not(test))]
use download::DownloadManager;
#[cfg(not(test))]
use parking_lot::Mutex;
#[cfg(not(test))]
use sources::{stream_cache::StreamCache, SidecarManager};
#[cfg(not(test))]
use std::sync::Arc;
#[cfg(not(test))]
use tauri::Manager;

#[cfg(not(test))]
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let cfg = AppConfig::load();
    let startup_library_paths = cfg.library_paths.clone();

    // Ensure data directory exists
    let data_dir = AppConfig::data_dir();
    std::fs::create_dir_all(&data_dir).expect("failed to create data directory");

    // Init database
    let db_path = AppConfig::db_path();
    let db = db::init_db(&db_path).expect("failed to initialize database");
    #[cfg(target_os = "ios")]
    if let Ok(home) = std::env::var("HOME") {
        match metadata::device_files::rebase_stored_paths(&db, &home) {
            Ok(0) => {}
            Ok(moved) => log::info!("updated {moved} file paths after the app moved"),
            Err(error) => log::warn!("could not update moved file paths: {error}"),
        }
    }
    let startup_download_db = db.clone();
    let _ = std::thread::Builder::new()
        .name("download-file-reconcile".to_string())
        .spawn(move || {
            if let Err(error) = download::reconcile_download_files(&startup_download_db) {
                log::warn!("download reconciliation failed: {error}");
            }
            if let Err(error) = download::sync_completed_download_sources(&startup_download_db) {
                log::warn!("download source synchronization failed: {error}");
            }
        });

    // Init audio engine
    let engine = Arc::new(AudioEngine::new(db.clone()));
    let engine_for_setup = Arc::clone(&engine);

    // Config state
    let config_state: ConfigState = Arc::new(Mutex::new(cfg));

    // Sidecar manager (lazy-started)
    let sidecar = Arc::new(SidecarManager::new());
    let downloads = Arc::new(DownloadManager::default());

    // Stream URL pre-resolution cache
    let stream_cache: StreamCache =
        Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    let external_search_runtime = Arc::new(ExternalSearchRuntime::default());
    let startup_db = db.clone();

    #[cfg_attr(any(target_os = "ios", target_os = "android"), allow(unused_mut))]
    let mut builder = tauri::Builder::default();

    // Must be the first plugin. A second launch (double-clicking the app, or
    // Windows/Linux opening a mewsik:// share link) hands its arguments to
    // the running app, which raises its window; the deep-link feature turns
    // the link into an open-url event there.
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.unminimize();
                let _ = window.show();
                let _ = window.set_focus();
            }
        }));
    }

    #[cfg_attr(any(target_os = "ios", target_os = "android"), allow(unused_mut))]
    let mut builder = builder
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(
            tauri_plugin_log::Builder::default()
                .level(log::LevelFilter::Info)
                .max_file_size(512_000)
                .build(),
        );

    // Process restart and the updater have no mobile implementation.
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    {
        builder = builder.plugin(tauri_plugin_process::init());

        // A local/source build intentionally has no updater key or endpoint.
        // The updater plugin treats a missing config as an initialization
        // error, so it must only be registered in the guarded release build
        // that supplies both the generated config and this compile-time
        // channel marker.
        if option_env!("MEWSIK_UPDATE_CHANNEL")
            .map(str::trim)
            .is_some_and(|channel| !channel.is_empty())
        {
            builder = builder.plugin(tauri_plugin_updater::Builder::new().build());
        }
    }

    let app = builder
        .setup(move |app| {
            // Installers register mewsik:// on Windows and Mac; a dev build
            // registers itself so share links can be tested from source.
            #[cfg(all(debug_assertions, any(windows, target_os = "linux")))]
            {
                use tauri_plugin_deep_link::DeepLinkExt;
                if let Err(e) = app.deep_link().register_all() {
                    log::warn!("could not register mewsik:// links: {e}");
                }
            }
            external_tools::configure_runtime_resource_dir(app.path().resource_dir()?)?;
            stations::health::spawn_favorite_station_health_check(startup_db.clone());
            stations::scenes::spawn_startup_refresh(startup_db.clone());
            stations::scenes::spawn_daily_cache_health_sweep(startup_db.clone());
            engine_for_setup.set_app_handle(app.handle().clone());
            sources::web_providers::set_app_handle(app.handle().clone());
            // Pick up files added since the last launch (downloads, copies)
            // without anyone pressing Scan.
            let scan_db = startup_db.clone();
            let scan_paths = startup_library_paths.clone();
            let scan_app = app.handle().clone();
            let _ = std::thread::Builder::new()
                .name("startup-library-scan".to_string())
                .spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(3));
                    commands::library::scan_all_blocking(&scan_db, &scan_paths, Some(&scan_app));
                });
            Ok(())
        })
        .manage(db)
        .manage(engine)
        .manage(config_state)
        .manage(sidecar)
        .manage(downloads)
        .manage(stream_cache)
        .manage(external_search_runtime)
        .invoke_handler(tauri::generate_handler![
            // Library
            commands::library::scan_library,
            commands::library::is_library_scanning,
            commands::library::get_library_tracks,
            commands::library::get_all_artists,
            commands::library::get_all_albums,
            commands::library::get_artist,
            commands::library::get_artist_tracks,
            commands::library::get_album_tracks,
            commands::library::save_to_library,
            commands::library::remove_from_library,
            // Playback
            commands::playback::play_recording,
            commands::playback::pause,
            commands::playback::stop_playback,
            commands::playback::resume,
            commands::playback::seek,
            commands::playback::set_volume,
            commands::playback::next_track,
            commands::playback::prev_track,
            commands::playback::set_shuffle,
            commands::playback::set_repeat,
            commands::playback::get_playback_state,
            commands::playback::get_playback_waveform,
            commands::playback::play_tracks_from,
            commands::playback::add_to_queue,
            commands::playback::play_next,
            commands::playback::play_queue_index,
            commands::playback::play_queue_entry,
            commands::playback::get_queue,
            commands::playback::remove_from_queue,
            commands::playback::remove_queue_entry,
            commands::playback::clear_queue,
            // Playlists
            commands::playlists::get_playlists,
            commands::playlists::create_playlist,
            commands::playlists::delete_playlist,
            commands::playlists::add_to_playlist,
            commands::playlists::remove_from_playlist,
            commands::playlists::get_playlist_tracks,
            commands::playlists::reorder_playlist_track,
            commands::playlists::update_playlist,
            commands::playlists::get_playlist_share_items,
            commands::playlists::match_shared_tracks,
            commands::playlists::create_playlist_from_recordings,
            // Search
            commands::search::search_library,
            // Settings
            commands::settings::get_settings,
            commands::settings::update_library_paths,
            commands::settings::get_library_paths,
            commands::release::get_release_runtime_info,
            commands::release::prepare_update_install,
            commands::release::get_latest_release,
            commands::release::open_testflight,
            commands::diagnostics::save_log_file,
            // Smart playlists
            commands::smart_playlists::create_smart_playlist,
            commands::smart_playlists::evaluate_smart_playlist,
            // External search
            commands::external_search::search_external,
            commands::external_search::trending_tracks,
            commands::external_search::search_all_sources,
            commands::external_search::ensure_external_recording,
            commands::external_search::play_external,
            commands::external_search::play_external_context,
            commands::external_search::start_sidecar,
            commands::external_search::stop_sidecar,
            commands::external_search::sidecar_status,
            sources::web_providers::providers_reply,
            sources::web_providers::providers_eval,
            sources::web_providers::native_fetch,
            // Downloads
            commands::downloads::get_downloads,
            commands::downloads::refresh_download_files,
            commands::downloads::get_download_location,
            commands::downloads::set_download_location,
            commands::downloads::reset_download_location,
            commands::downloads::reveal_download_location,
            commands::downloads::download_recording,
            commands::downloads::cancel_download,
            commands::downloads::delete_download,
            commands::downloads::reveal_download_path,
            // Visual score (track analysis)
            commands::analysis::get_track_analysis,
            commands::analysis::request_track_analysis,
            // Stations
            commands::stations::search_radio_stations,
            commands::stations::random_station,
            commands::stations::get_station,
            commands::stations::search_radio_stations_advanced,
            commands::stations::search_radio_stations_by_tags,
            commands::stations::browse_radio_stations,
            commands::stations::get_radio_station_details,
            commands::stations::save_station,
            commands::stations::get_favorite_stations,
            commands::stations::get_station_logo,
            commands::stations::verify_favorite_stations,
            commands::stations::verify_station_urls,
            commands::stations::toggle_station_favorite,
            commands::stations::get_station_songs,
            commands::stations::delete_station_song,
            commands::stations::play_station,
            commands::stations::play_station_search_result,
            commands::stations::seed_favorite_stations_from_bundle,
            commands::stations::get_station_discovery,
            commands::stations::refresh_station_scenes,
            commands::stations::get_station_scenes,
            commands::stations::get_scene_stations,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    app.run(|app_handle, event| {
        if matches!(event, tauri::RunEvent::Exit) {
            app_handle.state::<Arc<SidecarManager>>().shutdown();
            app_handle.state::<Arc<AudioEngine>>().shutdown_for_exit();
        }
    });
}
