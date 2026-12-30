//! Lower the WebView2 memory target without suspending scripts or SSH events.
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tauri::{Manager, WebviewWindow, WindowEvent};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    ICoreWebView2_19, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW,
    COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
};
use windows_core::Interface;

pub fn install(window: &WebviewWindow) {
    let app = window.app_handle().clone();
    let label = window.label().to_owned();
    let generation = Arc::new(AtomicU64::new(0));
    window.on_window_event(move |event| {
        let focused = match event {
            WindowEvent::Focused(focused) => *focused,
            WindowEvent::Destroyed => {
                generation.fetch_add(1, Ordering::Relaxed);
                return;
            }
            _ => return,
        };
        let ticket = generation.fetch_add(1, Ordering::Relaxed) + 1;
        let generation = generation.clone();
        let app = app.clone();
        let label = label.clone();
        tauri::async_runtime::spawn(async move {
            // Avoid evicting caches during quick switches or native dialogs.
            if !focused {
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
            if generation.load(Ordering::Relaxed) != ticket {
                return;
            }
            let Some(window) = app.get_webview_window(&label) else {
                return;
            };
            let _ = window.with_webview(move |view| {
                if generation.load(Ordering::Relaxed) != ticket {
                    return;
                }
                let target = if focused {
                    COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
                } else {
                    COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
                };
                // The controller is accessed on its UI thread. Older runtimes
                // without ICoreWebView2_19 keep their default behavior.
                unsafe {
                    if let Ok(core) = view
                        .controller()
                        .CoreWebView2()
                        .and_then(|core| core.cast::<ICoreWebView2_19>())
                    {
                        let _ = core.SetMemoryUsageTargetLevel(target);
                    }
                }
            });
        });
    });
}
