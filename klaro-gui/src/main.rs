// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod commands;

use commands::*;
use luxpool::ThreadPool;
use tauri::Manager;
use tauri::path::BaseDirectory;

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(ThreadPool::new(
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4),
        ))
        .setup(|app| {
            let model_dir = app
                .path()
                .resolve("resources/models/ner", BaseDirectory::Resource)
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error>)?;

            std::thread::spawn(move || {
                let start = std::time::Instant::now();
                match klaro_core::ner::initialize_ner(&model_dir) {
                    Ok(_) => println!("NER initialized in {:?}", start.elapsed()),
                    Err(e) => eprintln!("Failed to initialize NER: {}", e),
                }
            });

            // Force console to use stderr so logs show up even in Tauri
            #[cfg(target_os = "macos")]
            {
                use std::io::Write;

                std::io::stdout().flush().ok();
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            process_file,
            get_supported_formats,
            get_pii_types,
            get_version_info,
            validate_files,
            cancel_operation,
            save_scrubbed_file,
            get_file_info
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
