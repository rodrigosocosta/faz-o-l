//! Faz o L — app desktop.
//!
//! A janela abre o site do servidor do Faz o L (o mesmo que roda no navegador).
//! Quando a página está dentro do app, o botão "Transmitir" chama os comandos
//! nativos daqui: captura de tela pela GPU, áudio do sistema sem o som do próprio
//! app e envio direto para o LiveKit.

mod headless;
mod hotkeys;
mod logfile;
mod mini;
mod server;
mod stream;
mod tray;
mod updater;

/// Modo de teste sem janela (`--test-stream`). Retorna o código de saída.
pub fn run_test_stream(args: &[String]) -> i32 {
    headless::run(args)
}

#[cfg(windows)]
mod audio;
#[cfg(windows)]
mod capture;
#[cfg(windows)]
mod hwenc;

pub fn run() {
    logfile::init();
    tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(hotkeys::plugin())
        .manage(stream::StreamState::default())
        .manage(updater::UpdateState::default())
        .manage(mini::MiniState::default())
        .manage(hotkeys::HotkeyState::default())
        .invoke_handler(tauri::generate_handler![
            server::app_version,
            updater::update_status,
            updater::check_update,
            server::get_server,
            server::set_server,
            stream::list_monitors,
            stream::list_windows,
            stream::gpu_encoder,
            stream::start_stream,
            stream::stop_stream,
            stream::set_audio_mix,
            stream::audio_levels,
            mini::set_mini_mode,
            hotkeys::set_clip_hotkeys,
            hotkeys::set_stream_hotkey,
            tray::show_main_window,
        ])
        .on_window_event(tray::on_window_event)
        .setup(|app| {
            server::open_main_window(app.handle())?;
            let _ = updater::spawn(app.handle().clone());
            hotkeys::register(app.handle());
            if let Err(err) = tray::setup(app.handle()) {
                log::warn!("não consegui criar o ícone da bandeja: {err}");
            }
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("erro ao iniciar o Faz o L");
}
