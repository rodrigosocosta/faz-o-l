//! Ícone na bandeja do Windows (ao lado do relógio).
//!
//! Minimizar esconde a janela e deixa o app só na bandeja; a página continua
//! conectada à sala. Clique no ícone reabre a janela. O menu tem a transmissão
//! rápida (mesma ação do atalho global: a página inicia com a pré-configuração
//! salva ou para a live) e Sair.

use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Listener, Manager, Runtime, Window, WindowEvent};

const TRAY_ID: &str = "main";
const START_TEXT: &str = "Iniciar transmissão rápida";
const STOP_TEXT: &str = "Parar transmissão";

/// Mostra a janela principal (saindo da bandeja ou de minimizada) e dá foco.
pub fn show_main<R: Runtime>(app: &AppHandle<R>) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

/// A página pede para aparecer (ex.: a transmissão rápida falhou e precisa explicar o motivo).
#[tauri::command]
pub fn show_main_window(app: AppHandle) {
    show_main(&app);
}

pub fn setup<R: Runtime>(app: &AppHandle<R>) -> tauri::Result<()> {
    let open = MenuItem::with_id(app, "open", "Abrir Faz o L", true, None::<&str>)?;
    let stream = MenuItem::with_id(app, "stream", START_TEXT, true, None::<&str>)?;
    let separator = PredefinedMenuItem::separator(app)?;
    let quit = MenuItem::with_id(app, "quit", "Sair", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &stream, &separator, &quit])?;

    let mut builder = TrayIconBuilder::with_id(TRAY_ID)
        .tooltip("Faz o L")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "open" => show_main(app),
            "stream" => {
                let _ = app.emit("stream-hotkey", "tray");
            }
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                show_main(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder.build(app)?;

    // O texto do menu e a dica do ícone acompanham o estado da live
    let handle = app.clone();
    app.listen_any("stream-state", move |event| {
        let live = serde_json::from_str::<serde_json::Value>(event.payload())
            .ok()
            .and_then(|v| v.get("state").and_then(|s| s.as_str()).map(|s| s == "live"))
            .unwrap_or(false);
        let _ = stream.set_text(if live { STOP_TEXT } else { START_TEXT });
        if let Some(tray) = handle.tray_by_id(TRAY_ID) {
            let _ = tray.set_tooltip(Some(if live { "Faz o L — ao vivo" } else { "Faz o L" }));
        }
    });
    Ok(())
}

/// Minimizar a janela principal manda o app para a bandeja.
pub fn on_window_event<R: Runtime>(window: &Window<R>, event: &WindowEvent) {
    if window.label() != "main" {
        return;
    }
    if let WindowEvent::Resized(_) = event {
        if window.is_minimized().unwrap_or(false) {
            let _ = window.hide();
        }
    }
}
