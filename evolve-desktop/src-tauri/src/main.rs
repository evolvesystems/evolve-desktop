// EvolveApp Desktop — Dual Webview Architecture
//
// Two webviews in one window:
//   - "sidebar" (56px, left) — local sidebar.html, persists across all page loads
//   - "content" (rest of width) — loads evolvepreneuriq.app
//
// Uses Tauri 2.x multi-webview (unstable feature).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem, Submenu},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    webview::PageLoadEvent,
    Emitter, Manager, WebviewUrl,
};
use tauri_plugin_updater::UpdaterExt;
use std::fs;
mod badge;
mod close_behavior;
mod diag;
mod hosts;
mod tray_total;
mod phone_url;
mod memlog;
mod park;
mod poll;
mod timing;
mod update_error;
mod offline_cache;
mod attach;

const APP_URL: &str = "https://evolvepreneuriq.app";
const SIDEBAR_WIDTH: f64 = 56.0;
const SIDEBAR_EXPANDED: f64 = 316.0;

// Helper: eval JS in a named webview
fn run_js(app: &tauri::AppHandle, label: &str, js: &str) {
    if let Some(wv) = app.get_webview(label) {
        let _ = wv.eval(js);
    }
}

// Emit an event directly to the standalone "sidebar" webview.
// emit_to("sidebar") converts to EventTarget::WebviewWindow which does NOT
// match a Webview added via window.add_child() — events are silently dropped.
// Webview::emit() targets the webview directly by its registered label.
fn emit_sidebar<S: serde::Serialize + Clone>(app: &tauri::AppHandle, event: &str, payload: S) {
    if let Some(wv) = app.get_webview("sidebar") {
        let _ = wv.emit(event, payload);
    }
}

fn nav_content(app: &tauri::AppHandle, url: &str) {
    // A deep link or tray item replaces any parked page: do not reload the old one over it (task 5469).
    PARK.forget();
    // Use JSON encoding instead of manual escaping. serde_json::to_string
    // produces a double-quoted JS string literal with all special characters
    // properly escaped, including backslashes. Manual replace('\'', "\\'") is
    // vulnerable to backslash injection: a URL containing \' becomes \\' in
    // the JS literal, which JS parses as a backslash + end-of-string, letting
    // whatever follows execute as code. Backslashes are valid in URL fragments
    // and come from deep-link paths (user-controlled evolveapp:// scheme).
    if let Ok(json_url) = serde_json::to_string(url) {
        run_js(app, "content", &format!("window.location.href={}", json_url));
    }
}


// =====================================================================
//  TAURI COMMANDS
// =====================================================================

#[tauri::command]
async fn get_app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}


#[tauri::command]
async fn save_cached_tabs(app: tauri::AppHandle, tabs_json: String) -> Result<(), String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    fs::write(dir.join("sidebar_tabs.json"), &tabs_json).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
async fn load_cached_tabs(app: tauri::AppHandle) -> Result<String, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    fs::read_to_string(dir.join("sidebar_tabs.json")).map_err(|e| e.to_string())
}

#[tauri::command]
async fn navigate_content(app: tauri::AppHandle, url: String) -> Result<(), String> {
    // Reject non-http(s) schemes so XSS in the content webview can't call this
    // command to load file:// paths or trigger arbitrary protocol handlers.
    // All legitimate callers (sidebar tab clicks, logo, logout) already pass
    // absolute https:// URLs. This mirrors the same guard in open_external_url.
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return Err("navigate_content: only http/https URLs are permitted".to_string());
    }
    nav_content(&app, &url);
    Ok(())
}

#[tauri::command]
async fn get_content_url(app: tauri::AppHandle) -> Result<String, String> {
    app.get_webview("content")
        .ok_or_else(|| "Content webview not found".to_string())
        .and_then(|wv| wv.url().map(|u| u.to_string()).map_err(|e| e.to_string()))
}

#[tauri::command]
async fn content_go_back(app: tauri::AppHandle) -> Result<(), String> {
    run_js(&app, "content", "history.back()");
    Ok(())
}

#[tauri::command]
async fn content_reload(app: tauri::AppHandle) -> Result<(), String> {
    run_js(&app, "content", "location.reload()");
    Ok(())
}

#[tauri::command]
async fn toggle_sidebar_config(app: tauri::AppHandle, open: bool) -> Result<(), String> {
    app.state::<SidebarExpanded>().0.store(open, std::sync::atomic::Ordering::SeqCst);
    let win = app.get_window("main").ok_or("Window not found")?;
    let phys = win.inner_size().map_err(|e| e.to_string())?;
    let scale = win.scale_factor().unwrap_or(1.0);
    let w = phys.width as f64 / scale;
    let h = phys.height as f64 / scale;
    let sw = if open { SIDEBAR_EXPANDED } else { SIDEBAR_WIDTH };

    if let Some(sb) = app.get_webview("sidebar") {
        let _ = sb.set_size(tauri::LogicalSize::new(sw, h));
    }
    if let Some(ct) = app.get_webview("content") {
        let _ = ct.set_position(tauri::LogicalPosition::new(sw, 0.0));
        let _ = ct.set_size(tauri::LogicalSize::new((w - sw).max(100.0), h));
    }
    Ok(())
}

/// Puts the sidebar and content webviews back to exactly the window's size (task: the Lab filled only the top half of the window on John's Windows laptop).
/// Called from every event that can change the window's real size or scale, not only Resized, and it logs once whenever the content view had drifted from the window.
fn sync_layout(app: &tauri::AppHandle) {
    let Some(win) = app.get_window("main") else { return };
    let (Ok(phys), scale) = (win.inner_size(), win.scale_factor().unwrap_or(1.0)) else { return };
    if phys.width == 0 || phys.height == 0 {
        return; // minimised: Windows reports a 0 x 0 client area
    }
    let w = phys.width as f64 / scale;
    let h = phys.height as f64 / scale;
    let sw = if app.state::<SidebarExpanded>().0.load(std::sync::atomic::Ordering::SeqCst) { SIDEBAR_EXPANDED } else { SIDEBAR_WIDTH };
    if let Some(ct) = app.get_webview("content") {
        if let Ok(cs) = ct.size() {
            let drift = (cs.height as i64 - phys.height as i64).abs();
            if drift > 2 {
                diag::log(&format!("layout drift: window {}x{} px scale {:.2}, content view {}x{} px: resized", phys.width, phys.height, scale, cs.width, cs.height));
            }
        }
        let _ = ct.set_position(tauri::LogicalPosition::new(sw, 0.0));
        let _ = ct.set_size(tauri::LogicalSize::new((w - sw).max(100.0), h));
    }
    if let Some(sb) = app.get_webview("sidebar") {
        let _ = sb.set_size(tauri::LogicalSize::new(sw, h));
    }
}

/// Show info modal centered in content webview
#[tauri::command]
async fn show_info_modal(app: tauri::AppHandle) -> Result<(), String> {
    info_modal(&app, false);
    Ok(())
}

/// The "Get the phone app" QR code as an inline SVG: black on white, error correction M, quiet zone, at least 256 px. Generated here, offline: no QR service, no request.
#[tauri::command]
async fn phone_app_qr(webview: tauri::Webview) -> Result<serde_json::Value, String> {
    if !offline_cache::from_app_origin(&webview) {
        return Err("phone_app_qr: not allowed from this page".to_string());
    }
    let url = phone_url::PHONE_APP_URL;
    if !phone_url::is_valid(url) {
        return Err("phone_app_qr: the configured URL is not an allowed download page".to_string());
    }
    let code = qrcode::QrCode::with_error_correction_level(url.as_bytes(), qrcode::EcLevel::M).map_err(|e| e.to_string())?;
    let svg = code
        .render::<qrcode::render::svg::Color>()
        .min_dimensions(256, 256)
        .quiet_zone(true)
        .dark_color(qrcode::render::svg::Color("#000000"))
        .light_color(qrcode::render::svg::Color("#ffffff"))
        .build();
    Ok(serde_json::json!({ "url": url, "svg": svg }))
}

fn info_modal(app: &tauri::AppHandle, open_qr: bool) {
    let version = env!("CARGO_PKG_VERSION").to_string();
    let js = format!(r##"
(function() {{
  var wantQr = {qr};
  if (document.getElementById('evolve-info-modal')) {{
    if (wantQr) {{ var q = document.getElementById('evolve-info-phone'); if (q && !document.getElementById('evolve-info-qrbox')) q.click(); return; }}
    document.getElementById('evolve-info-modal').remove();
    return;
  }}
  var overlay = document.createElement('div');
  overlay.id = 'evolve-info-modal';
  overlay.style.cssText = 'position:fixed;inset:0;z-index:99999;display:flex;align-items:center;justify-content:center;background:rgba(0,0,0,0.5);font-family:system-ui,-apple-system,sans-serif;';
  overlay.innerHTML = '<div style="background:#1e1e2e;border:1px solid rgba(255,255,255,0.1);border-radius:16px;padding:32px;min-width:340px;max-width:420px;color:#fff;box-shadow:0 20px 60px rgba(0,0,0,0.5);position:relative;">'
    + '<button id="evolve-info-close" style="position:absolute;top:12px;right:12px;width:32px;height:32px;border-radius:8px;border:none;background:rgba(255,255,255,0.08);color:rgba(255,255,255,0.6);font-size:18px;cursor:pointer;display:flex;align-items:center;justify-content:center;transition:all 0.15s;">&times;</button>'
    + '<div style="display:flex;align-items:center;gap:14px;margin-bottom:20px;">'
    + '<div style="width:48px;height:48px;border-radius:12px;background:linear-gradient(135deg,#9333ea,#3b82f6);display:flex;align-items:center;justify-content:center;color:#fff;font-weight:700;font-size:20px;flex-shrink:0;">E</div>'
    + '<div><div style="font-size:18px;font-weight:600;">EvolveApp Desktop</div><div style="font-size:13px;color:rgba(255,255,255,0.5);margin-top:2px;">Business Management Suite</div></div></div>'
    + '<div style="background:rgba(255,255,255,0.05);border-radius:10px;padding:14px;display:flex;flex-direction:column;gap:8px;">'
    + '<div style="display:flex;justify-content:space-between;font-size:13px;"><span style="color:rgba(255,255,255,0.5);">Version</span><span style="font-weight:500;">v{ver}</span></div>'
    + '<div style="display:flex;justify-content:space-between;font-size:13px;"><span style="color:rgba(255,255,255,0.5);">Latest</span><span id="evolve-info-latest" style="font-weight:500;">checking...</span></div>'
    + '</div>'
    + '<button id="evolve-info-check-update" style="width:100%;margin-top:16px;padding:10px;border-radius:10px;border:1px solid rgba(255,255,255,0.15);background:none;color:rgba(255,255,255,0.7);font-size:13px;cursor:pointer;font-family:system-ui;transition:all 0.15s;">Check for Updates</button>'
    + '<button id="evolve-info-download" style="width:100%;margin-top:8px;padding:10px;border-radius:10px;border:none;background:#3b82f6;color:#fff;font-size:13px;font-weight:500;cursor:pointer;font-family:system-ui;">Open download page</button>'
    + '<button id="evolve-info-phone" style="width:100%;margin-top:8px;padding:10px;border-radius:10px;border:1px solid rgba(255,255,255,0.15);background:none;color:rgba(255,255,255,0.7);font-size:13px;cursor:pointer;font-family:system-ui;">Get the phone app (QR code)</button>'
    + '<div id="evolve-info-phone-slot"></div>'
    + '</div>';
  document.body.appendChild(overlay);
  overlay.onclick = function(e) {{ if (e.target === overlay) overlay.remove(); }};
  document.getElementById('evolve-info-close').onclick = function() {{ overlay.remove(); }};
  document.getElementById('evolve-info-close').onmouseenter = function() {{ this.style.background='rgba(255,255,255,0.15)'; this.style.color='#fff'; }};
  document.getElementById('evolve-info-close').onmouseleave = function() {{ this.style.background='rgba(255,255,255,0.08)'; this.style.color='rgba(255,255,255,0.6)'; }};
  document.getElementById('evolve-info-download').onclick = function() {{
    window.__TAURI_INTERNALS__.invoke('open_external_url', {{ url: 'https://evolvepreneuriq.app/download' }}).catch(function() {{}});
  }};
  document.getElementById('evolve-info-check-update').onclick = function() {{
    var btn = this;
    btn.textContent = 'Checking...';
    btn.disabled = true;
    window.__TAURI_INTERNALS__.invoke('check_for_updates').then(function() {{
      overlay.remove();
    }}).catch(function() {{
      btn.disabled = false;
      btn.textContent = 'Check for Updates';
      var errEl = document.getElementById('evolve-info-check-err');
      if (!errEl) {{
        errEl = document.createElement('div');
        errEl.id = 'evolve-info-check-err';
        errEl.style.cssText = 'font-size:12px;color:#ef4444;text-align:center;margin-top:8px;';
        btn.parentNode.appendChild(errEl);
      }}
      errEl.textContent = 'Update check failed — check your connection and try again';
    }});
  }};
  document.getElementById('evolve-info-phone').onclick = function() {{
    var slot = document.getElementById('evolve-info-phone-slot');
    if (document.getElementById('evolve-info-qrbox')) {{ slot.innerHTML = ''; return; }}
    window.__TAURI_INTERNALS__.invoke('phone_app_qr').then(function(r) {{
      var box = document.createElement('div');
      box.id = 'evolve-info-qrbox';
      box.style.cssText = 'margin-top:16px;text-align:center;';
      var card = document.createElement('div');
      card.style.cssText = 'background:#fff;border-radius:12px;padding:12px;display:inline-block;line-height:0;';
      card.setAttribute('role', 'img');
      card.setAttribute('aria-label', 'QR code for the phone app download page');
      card.innerHTML = r.svg;
      var svg = card.querySelector('svg');
      if (svg) {{ svg.style.width = '256px'; svg.style.height = '256px'; }}
      var hint = document.createElement('div');
      hint.style.cssText = 'font-size:13px;color:rgba(255,255,255,0.8);margin-top:10px;';
      hint.textContent = 'Scan with your phone camera';
      var link = document.createElement('div');
      link.style.cssText = 'font-size:11px;color:rgba(255,255,255,0.5);margin-top:4px;word-break:break-all;';
      link.textContent = r.url;
      var copy = document.createElement('button');
      copy.textContent = 'Copy link';
      copy.setAttribute('aria-label', 'Copy the download link');
      copy.style.cssText = 'margin-top:8px;padding:6px 14px;border-radius:8px;border:1px solid rgba(255,255,255,0.15);background:none;color:rgba(255,255,255,0.7);font-size:12px;cursor:pointer;font-family:system-ui;';
      copy.onclick = function() {{
        if (navigator.clipboard) {{ navigator.clipboard.writeText(r.url).then(function() {{ copy.textContent = 'Copied'; }}).catch(function() {{}}); }}
      }};
      box.appendChild(card); box.appendChild(hint); box.appendChild(link); box.appendChild(copy);
      slot.appendChild(box);
    }}).catch(function() {{
      slot.innerHTML = '<div style="font-size:12px;color:#ef4444;text-align:center;margin-top:8px;">Could not make the QR code</div>';
    }});
  }};
  if (wantQr) {{ document.getElementById('evolve-info-phone').click(); }}
  fetch('https://evolvepreneuriq.app/api/v1/desktop/version').then(function(r){{ return r.json(); }}).then(function(d){{
    var el = document.getElementById('evolve-info-latest');
    if (el && d.version) {{
      el.textContent = 'v' + d.version;
      if (d.version !== '{ver}') {{
        el.style.color = '#f59e0b';
        var dl = document.getElementById('evolve-info-download');
        if (dl) {{ dl.textContent = 'Download v' + d.version; }}
      }}
    }}
  }}).catch(function(){{}});
}})();
"##, ver = version, qr = if open_qr { "true" } else { "false" });
    run_js(app, "content", &js);
}

/// Check for updates using tauri-plugin-updater, show progress in content webview
#[tauri::command]
async fn check_for_updates(app: tauri::AppHandle) -> Result<(), String> {
    let updater = app.updater().map_err(|e| e.to_string())?;
    let update = updater.check().await.map_err(|e| e.to_string())?;

    match update {
        Some(update) => {
            let version = update.version.clone();
            let body = update.body.clone().unwrap_or_default();

            // Show update-available modal in content webview.
            // version and body come from the update server — use serde_json to
            // produce safe JS string literals, then assign via textContent so
            // no server-supplied text is ever parsed as HTML (innerHTML XSS).
            let ver_json = serde_json::to_string(&version).unwrap_or_else(|_| "\"\"".to_string());
            let notes_json = serde_json::to_string(&body).unwrap_or_else(|_| "\"\"".to_string());
            let js = format!(
                r##"
(function() {{
  var _v={ver_json}; var _n={notes_json};
  if (document.getElementById('evolve-update-modal')) document.getElementById('evolve-update-modal').remove();
  var o = document.createElement('div');
  o.id = 'evolve-update-modal';
  o.style.cssText = 'position:fixed;inset:0;z-index:99999;display:flex;align-items:center;justify-content:center;background:rgba(0,0,0,0.5);font-family:system-ui,-apple-system,sans-serif;';
  o.innerHTML = '<div style="background:#1e1e2e;border:1px solid rgba(255,255,255,0.1);border-radius:16px;padding:32px;min-width:380px;max-width:460px;color:#fff;box-shadow:0 20px 60px rgba(0,0,0,0.5);position:relative;">'
    + '<div style="font-size:18px;font-weight:600;margin-bottom:6px;">Update Available</div>'
    + '<div id="evolve-update-ver-line" style="font-size:13px;color:rgba(255,255,255,0.5);margin-bottom:16px;"></div>'
    + '<div id="evolve-update-notes" style="background:rgba(255,255,255,0.05);border-radius:10px;padding:12px;font-size:12px;color:rgba(255,255,255,0.6);margin-bottom:16px;max-height:120px;overflow-y:auto;white-space:pre-wrap;"></div>'
    + '<div id="evolve-update-progress" style="display:none;margin-bottom:16px;">'
    + '<div style="font-size:12px;color:rgba(255,255,255,0.5);margin-bottom:6px;" id="evolve-update-status">Downloading...</div>'
    + '<div style="height:6px;background:rgba(255,255,255,0.1);border-radius:3px;overflow:hidden;"><div id="evolve-update-bar" style="height:100%;background:#3b82f6;border-radius:3px;width:0%;transition:width 0.3s;"></div></div>'
    + '</div>'
    + '<div style="display:flex;gap:10px;">'
    + '<button id="evolve-update-install" style="flex:1;padding:10px;border-radius:10px;border:none;background:#3b82f6;color:#fff;font-size:13px;font-weight:500;cursor:pointer;font-family:system-ui;">Install &amp; Restart</button>'
    + '<button id="evolve-update-later" style="flex:1;padding:10px;border-radius:10px;border:1px solid rgba(255,255,255,0.15);background:none;color:rgba(255,255,255,0.6);font-size:13px;cursor:pointer;font-family:system-ui;">Later</button>'
    + '</div></div>';
  document.body.appendChild(o);
  document.getElementById('evolve-update-ver-line').textContent = 'Version ' + _v + ' is ready to install';
  document.getElementById('evolve-update-notes').textContent = _n;
  o.onclick = function(e) {{ if (e.target === o) o.remove(); }};
  document.getElementById('evolve-update-later').onclick = function() {{ o.remove(); }};
  document.getElementById('evolve-update-install').onclick = function() {{
    document.getElementById('evolve-update-install').disabled = true;
    document.getElementById('evolve-update-install').textContent = 'Downloading...';
    document.getElementById('evolve-update-install').style.opacity = '0.6';
    document.getElementById('evolve-update-later').style.display = 'none';
    document.getElementById('evolve-update-progress').style.display = 'block';
    o.onclick = null;
    window.__TAURI_INTERNALS__.invoke('install_update').catch(function(err) {{
      var em = String(err || ''); var ek = em.split('|')[0];
      var texts = {{
        network: 'Could not download the update — check your internet connection and try again.',
        signature: 'The update failed its security check. Download the app again from evolvepreneuriq.app/download.',
        install: 'The update downloaded but could not be installed. On a Mac, make sure EvolveApp is in the Applications folder (not running from the disk image or Downloads). Details are in the log (tray menu, Open log folder).',
        consumed: 'The update was already used — press Try Again.'
      }};
      document.getElementById('evolve-update-status').textContent = texts[ek] || ('Update failed: ' + em.slice(0, 160));
      document.getElementById('evolve-update-install').textContent = 'Try Again';
      document.getElementById('evolve-update-install').style.opacity = '';
      document.getElementById('evolve-update-install').disabled = false;
      document.getElementById('evolve-update-install').onclick = function() {{
        o.remove();
        window.__TAURI_INTERNALS__.invoke('check_for_updates');
      }};
      document.getElementById('evolve-update-later').style.display = '';
      o.onclick = function(e) {{ if (e.target === o) o.remove(); }};
    }});
  }};
}})();
"##,
                ver_json = ver_json,
                notes_json = notes_json
            );
            run_js(&app, "content", &js);

            // Store the update in app state for install_update to use
            *app.state::<PendingUpdate>().0.lock().unwrap() = Some(update);
        }
        None => {
            // No update available — show brief toast
            run_js(&app, "content", r##"
(function() {
  var t = document.createElement('div');
  t.style.cssText = 'position:fixed;top:20px;right:20px;z-index:99999;background:#1e1e2e;border:1px solid rgba(255,255,255,0.1);border-radius:10px;padding:12px 20px;color:#fff;font-size:13px;font-family:system-ui;box-shadow:0 8px 24px rgba(0,0,0,0.4);';
  t.textContent = 'You are on the latest version!';
  document.body.appendChild(t);
  setTimeout(function() { t.remove(); }, 3000);
})();
"##);
        }
    }

    Ok(())
}

struct PendingUpdate(std::sync::Mutex<Option<tauri_plugin_updater::Update>>);
struct SidebarExpanded(std::sync::atomic::AtomicBool);

/// Called when user clicks "Install & Restart" — downloads and installs the update
#[tauri::command]
async fn install_update(app: tauri::AppHandle) -> Result<(), String> {
    use update_error::{classify, encode, Stage};

    let update = {
        let state = app.try_state::<PendingUpdate>()
            .ok_or_else(|| encode(update_error::Kind::Consumed, "No pending update"))?;
        let mut guard = state.0.lock().map_err(|e| e.to_string())?;
        guard.take().ok_or_else(|| encode(update_error::Kind::Consumed, "Update already consumed"))?
    };
    diag::log(&format!("update: installing {} (current {}, {} {})", update.version, env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH));

    let app2 = app.clone();
    let app3 = app.clone();
    let mut downloaded: u64 = 0;

    // Download and install are separate steps so the error can say which one failed.
    let bytes = match update.download(
        move |chunk_len, total_len| {
            downloaded += chunk_len as u64;
            let total_str = match total_len {
                Some(t) if t > 0 => format!(" / {:.1} MB", t as f64 / 1_048_576.0),
                _ => String::new(),
            };
            let bar_width = match total_len {
                Some(t) if t > 0 => format!("{}%", (downloaded * 100) / t),
                _ => "50%".into(),
            };
            let js = format!(
                "document.getElementById('evolve-update-status').textContent='Downloading... {:.1} MB{}';document.getElementById('evolve-update-bar').style.width='{}';",
                downloaded as f64 / 1_048_576.0, total_str, bar_width
            );
            run_js(&app2, "content", &js);
        },
        move || {
            run_js(&app3, "content",
                "document.getElementById('evolve-update-status').textContent='Installing... app will restart';document.getElementById('evolve-update-bar').style.width='100%';"
            );
        },
    ).await {
        Ok(b) => b,
        Err(e) => {
            let msg = e.to_string();
            let kind = classify(Stage::Download, &msg);
            diag::log(&format!("update: download failed ({}): {}", kind.code(), msg));
            return Err(encode(kind, &msg));
        }
    };
    diag::log(&format!("update: downloaded {} bytes, installing", bytes.len()));

    if let Err(e) = update.install(bytes) {
        let msg = e.to_string();
        let kind = classify(Stage::Install, &msg);
        diag::log(&format!("update: install failed ({}): {}", kind.code(), msg));
        return Err(encode(kind, &msg));
    }
    diag::log("update: installed, restarting");

    // The app should restart automatically after install.
    // If it doesn't (some platforms), force a relaunch:
    app.restart();
}

/// Open a URL in the system browser. Used for external links (target="_blank",
/// third-party domains) that should not navigate the content webview itself.
/// Only http / https / mailto are allowed — anything else is rejected.
#[tauri::command]
async fn open_external_url(app: tauri::AppHandle, url: String) -> Result<(), String> {
    use tauri_plugin_shell::ShellExt;
    if !url.starts_with("https://") && !url.starts_with("http://") && !url.starts_with("mailto:") {
        return Err("Only http/https/mailto URLs are supported".to_string());
    }
    app.shell().open(&url, None).map_err(|e| e.to_string())
}

/// Called from content webview JS to relay tabs data to sidebar
#[tauri::command]
async fn relay_tabs_to_sidebar(app: tauri::AppHandle, tabs_json: String) -> Result<(), String> {
    TIMING.tabs_answered(poll::now_secs());
    emit_sidebar(&app, "tabs-loaded", &tabs_json);
    Ok(())
}

/// 2.4.30: the chat:unread window-message listener, injected on app pages (its own file so its logic is tested under node).
const CHAT_UNREAD_JS: &str = include_str!("chat_unread.js");

/// Called from content webview JS to relay badge data to sidebar
#[tauri::command]
async fn relay_badges_to_sidebar(app: tauri::AppHandle, badges_json: String) -> Result<(), String> {
    emit_sidebar(&app, "badge-update", &badges_json);
    notify_on_new_mail(&app, &badges_json);
    notify_lab(&app, &badges_json);
    // 2.4.31: the same poll answer feeds the one number on the app icon (mail + chat).
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&badges_json) {
        if let Some(n) = v.get("unread_emails").and_then(|n| n.as_i64()) {
            MAIL_UNREAD.store(tray_total::clamp(n), std::sync::atomic::Ordering::SeqCst);
        }
        if let Some(n) = v.get("unread_chats").and_then(|n| n.as_i64()) {
            CHAT_UNREAD.store(tray_total::clamp(n), std::sync::atomic::Ordering::SeqCst);
        }
        refresh_tray_total(&app);
    }
    Ok(())
}

/// 2.4.31: last unread counts seen (-1 = not known yet): chat from the page message or the poll, mail from the poll. Their sum is the number on the app icon.
static CHAT_UNREAD: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(-1);
static MAIL_UNREAD: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(-1);

/// Show chat + mail unread as ONE number on the app icon: Windows gets a drawn overlay on the taskbar button, macOS the dock badge, Linux the launcher count
/// (platforms that do not support one ignore the call). 0 clears it. Counts only.
fn refresh_tray_total(app: &tauri::AppHandle) {
    if !hosts::TRAY_NUMBER {
        return;
    }
    let total = tray_total::total(CHAT_UNREAD.load(std::sync::atomic::Ordering::SeqCst), MAIL_UNREAD.load(std::sync::atomic::Ordering::SeqCst));
    if let Some(w) = app.get_window("main") {
        let _ = w.set_badge_count(badge::badge_value(total));
        #[cfg(target_os = "windows")]
        {
            let icon = badge::overlay_rgba(total).map(|px| tauri::image::Image::new_owned(px, badge::SIZE, badge::SIZE));
            let _ = w.set_overlay_icon(icon);
        }
    }
}

/// 2.4.30: the chat page announced its unread total (window message chat:unread, src/chat_unread.js). Moves ONLY the sidebar's chat badge:
/// the badge-update event carries email and Lab too and would zero them, so this has its own event.
#[tauri::command]
async fn relay_chat_unread(app: tauri::AppHandle, total: i64) -> Result<(), String> {
    emit_sidebar(&app, "chat-unread", hosts::clamp_total(total));
    CHAT_UNREAD.store(hosts::clamp_total(total), std::sync::atomic::Ordering::SeqCst);
    refresh_tray_total(&app);
    Ok(())
}

// ---------------------------------------------------------------------------
//  Lab quick-send: a global hotkey (Ctrl+Shift+L, Cmd+Shift+L on a Mac) that opens a small always-on-top
//  window on the EIQ page /admin/lab/quick-send. Only registered for accounts the server says have Lab
//  access (the `lab` key of check-notifications), so other users never lose that key combination.
// ---------------------------------------------------------------------------
const QUICK_SEND_LABEL: &str = "quick-send";
static QUICK_SHORTCUT_TRIED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static QUICK_SHORTCUT_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn quick_send_shortcut() -> tauri_plugin_global_shortcut::Shortcut {
    use tauri_plugin_global_shortcut::{Code, Modifiers, Shortcut};
    #[cfg(target_os = "macos")]
    let mods = Modifiers::SUPER | Modifiers::SHIFT;
    #[cfg(not(target_os = "macos"))]
    let mods = Modifiers::CONTROL | Modifiers::SHIFT;
    Shortcut::new(Some(mods), Code::KeyL)
}

/// Register the hotkey once Lab access is confirmed, release it if access goes away (sign-out).
/// A key combination another program already owns is tried once and then left alone.
fn sync_quick_send_shortcut(app: &tauri::AppHandle, has_lab: bool) {
    use std::sync::atomic::Ordering::SeqCst;
    use tauri_plugin_global_shortcut::GlobalShortcutExt;
    let on = QUICK_SHORTCUT_ON.load(SeqCst);
    if has_lab && !on && !QUICK_SHORTCUT_TRIED.swap(true, SeqCst) {
        match app.global_shortcut().register(quick_send_shortcut()) {
            Ok(_) => QUICK_SHORTCUT_ON.store(true, SeqCst),
            Err(e) => eprintln!("[quick-send] could not register the hotkey: {}", e),
        }
    } else if !has_lab && on {
        let _ = app.global_shortcut().unregister(quick_send_shortcut());
        QUICK_SHORTCUT_ON.store(false, SeqCst);
        QUICK_SHORTCUT_TRIED.store(false, SeqCst);
    }
}

fn open_quick_send(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window(QUICK_SEND_LABEL) {
        let _ = w.show();
        let _ = w.set_focus();
        return;
    }
    let url = format!("{}/admin/lab/quick-send", APP_URL);
    if let Ok(parsed) = url.parse() {
        let _ = tauri::WebviewWindowBuilder::new(app, QUICK_SEND_LABEL, tauri::WebviewUrl::External(parsed))
            .title("Send to a Lab tab")
            .inner_size(460.0, 380.0)
            .resizable(true)
            .always_on_top(true)
            .center()
            .focused(true)
            .build();
    }
}

/// Lets the quick-send page close its own window (Esc, after a send). Refused for any other webview.
#[tauri::command]
async fn close_quick_send(app: tauri::AppHandle, webview: tauri::Webview) -> Result<(), String> {
    if webview.label() != QUICK_SEND_LABEL {
        return Err("close_quick_send: not allowed from this webview".to_string());
    }
    if let Some(w) = app.get_webview_window(QUICK_SEND_LABEL) {
        w.close().map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Set when the window is focused: the update thread checks for a new version now instead of waiting.
static UPDATE_CHECK_NOW: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Unix seconds of the last focus-triggered request (rate limit: once per 10 minutes).
static LAST_FOCUS_UPDATE_CHECK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[derive(Clone)]
struct LabItem {
    key: String,
    runner_id: String,
    tab_id: String,
    title: String,
    reason: String,
}

/// Keys of Lab alerts already shown (None = no poll seen yet, so the first poll only sets the
/// baseline and launching the app never notifies for things that were already waiting).
static LAB_NOTIFIED: std::sync::Mutex<Option<std::collections::HashSet<String>>> = std::sync::Mutex::new(None);
/// Signature of the Lab items currently in the tray menu (rebuild only when it changes).
static LAB_MENU_SIG: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

fn is_uuid(s: &str) -> bool {
    s.len() == 36 && s.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

fn short(s: &str, max: usize) -> String {
    if s.chars().count() <= max { s.to_string() } else { format!("{}…", s.chars().take(max - 1).collect::<String>()) }
}

fn str_of(v: &serde_json::Value, k: &str) -> String {
    v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string()
}

/// `host/path` of a page address for the log: never the query string or fragment (they can carry tokens or text).
fn host_path(url: &tauri::Url) -> String {
    format!("{}{}", url.host_str().unwrap_or("?"), url.path())
}

/// Open the folder holding evolveapp.log in the system file manager (tray: "Open log folder").
fn open_log_folder() {
    let Some(dir) = diag::log_dir() else { return };
    #[cfg(target_os = "windows")]
    let opener = "explorer";
    #[cfg(target_os = "macos")]
    let opener = "open";
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    let opener = "xdg-open";
    if let Err(e) = std::process::Command::new(opener).arg(&dir).spawn() {
        diag::log(&format!("could not open the log folder: {}", e));
    }
}

/// Tray menu: Lab tabs that need you first (click opens that tab), then the usual shortcuts.
fn build_tray_menu(app: &tauri::AppHandle, lab: &[LabItem]) -> tauri::Result<Menu<tauri::Wry>> {
    let menu = Menu::new(app)?;
    for it in lab.iter().take(5) {
        let label = format!("Lab: {} — {}", short(&it.title, 28), short(&it.reason, 32));
        menu.append(&MenuItem::with_id(app, format!("lab:{}:{}", it.runner_id, it.tab_id), label, true, None::<&str>)?)?;
    }
    if !lab.is_empty() {
        menu.append(&PredefinedMenuItem::separator(app)?)?;
    }
    menu.append(&MenuItem::with_id(app, "lab_home", "Lab", true, None::<&str>)?)?;
    menu.append(&MenuItem::with_id(app, "email", "Email", true, None::<&str>)?)?;
    menu.append(&MenuItem::with_id(app, "chat", "Team Chat", true, None::<&str>)?)?;
    menu.append(&MenuItem::with_id(app, "docs", "Evolve Docs", true, None::<&str>)?)?;
    menu.append(&MenuItem::with_id(app, "va", "VA Assistant", true, None::<&str>)?)?;
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    menu.append(&MenuItem::with_id(app, "dashboard", "Dashboard", true, None::<&str>)?)?;
    menu.append(&MenuItem::with_id(app, "crm", "CRM Contacts", true, None::<&str>)?)?;
    menu.append(&MenuItem::with_id(app, "calendar", "Calendar", true, None::<&str>)?)?;
    menu.append(&MenuItem::with_id(app, "books", "Books", true, None::<&str>)?)?;
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    menu.append(&MenuItem::with_id(app, "phone_qr", "Get the phone app (QR code)", true, None::<&str>)?)?;
    menu.append(&MenuItem::with_id(app, "open_logs", "Open log folder (for support)", true, None::<&str>)?)?;
    menu.append(&MenuItem::with_id(app, "clear_session", "Clear Session & Login", true, None::<&str>)?)?;
    menu.append(&MenuItem::with_id(app, "quit", "Quit EvolveApp", true, None::<&str>)?)?;
    Ok(menu)
}

/// Lab tabs that need this person (the `lab` key of check-notifications; absent for people
/// without Lab access): OS notification once per new alert, tray tooltip + menu.
/// A desktop notification cannot be clicked through (the plugin has no desktop click handler),
/// so "open that tab" is the tray menu entry.
fn notify_lab(app: &tauri::AppHandle, badges_json: &str) {
    use tauri_plugin_notification::NotificationExt;
    diag::crumb("badge poll received");
    let root: serde_json::Value = match serde_json::from_str(badges_json) { Ok(v) => v, Err(_) => return };
    let (needs, items): (i64, Vec<LabItem>) = match root.get("lab") {
        Some(lab) => (
            lab.get("needs_you").and_then(|n| n.as_i64()).unwrap_or(0),
            lab.get("items").and_then(|i| i.as_array()).map(|a| a.iter().filter_map(|it| {
                let (runner_id, tab_id, key) = (str_of(it, "runner_id"), str_of(it, "tab_id"), str_of(it, "key"));
                if key.is_empty() || !is_uuid(&runner_id) || !is_uuid(&tab_id) { return None; }
                Some(LabItem { key, runner_id, tab_id, title: str_of(it, "title"), reason: str_of(it, "reason") })
            }).collect()).unwrap_or_default(),
        ),
        None => (0, Vec::new()),
    };

    // Which alerts are new since the last poll (first poll = baseline only).
    let (first, fresh): (bool, Vec<LabItem>) = {
        let mut guard = LAB_NOTIFIED.lock().unwrap();
        let first = guard.is_none();
        let seen = guard.get_or_insert_with(std::collections::HashSet::new);
        let fresh = items.iter().filter(|i| !seen.contains(&i.key)).cloned().collect();
        *seen = items.iter().map(|i| i.key.clone()).collect();
        (first, fresh)
    };
    if !first && !fresh.is_empty() {
        diag::log(&format!("showing {} Lab notification(s)", fresh.len()));
        let notify_started = std::time::Instant::now();
        if fresh.len() > 3 {
            let _ = app.notification().builder().title("EvolveApp Lab").body(format!("{} Lab tabs need you", fresh.len())).show();
        } else {
            for it in &fresh {
                let _ = app.notification().builder()
                    .title(format!("Lab: {}", short(&it.title, 60)))
                    .body(short(&it.reason, 120))
                    .show();
            }
        }
        if notify_started.elapsed().as_millis() >= 1000 {
            diag::log(&format!("SLOW notification took {} ms", notify_started.elapsed().as_millis()));
        }
    }

    // The quick-send hotkey exists only while the account has Lab access.
    sync_quick_send_shortcut(app, root.get("lab").is_some());

    // Tray: tooltip always, menu only when the item list changed.
    if let Some(tray) = app.tray_by_id("main") {
        // Says what the app knows, so a tooltip that looks "wrong" is self-explaining.
        let ver = env!("CARGO_PKG_VERSION");
        let tip = if root.get("lab").is_none() {
            format!("EvolveApp {} · Lab: not available for this account", ver)
        } else {
            match needs {
                0 => format!("EvolveApp {} · Lab: nothing needs you", ver),
                1 => format!("EvolveApp {} · Lab: 1 tab needs you", ver),
                n => format!("EvolveApp {} · Lab: {} tabs need you", ver, n),
            }
        };
        let _ = tray.set_tooltip(Some(tip));
        let sig = items.iter().map(|i| i.key.as_str()).collect::<Vec<_>>().join("|");
        let mut last = LAB_MENU_SIG.lock().unwrap();
        if *last != sig {
            if let Ok(menu) = build_tray_menu(app, &items) {
                let _ = tray.set_menu(Some(menu));
                *last = sig;
            }
        }
    }
}

/// Last unread-email count seen by the badge poll (-1 = no baseline yet).
static LAST_UNREAD_EMAILS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(-1);

/// Show a native OS notification when the unread-email count rises. The first
/// poll only sets the baseline, so launching the app never notifies for old mail.
fn notify_on_new_mail(app: &tauri::AppHandle, badges_json: &str) {
    use tauri_plugin_notification::NotificationExt;
    let unread = match serde_json::from_str::<serde_json::Value>(badges_json)
        .ok()
        .and_then(|v| v.get("unread_emails").and_then(|n| n.as_i64()))
    {
        Some(n) => n,
        None => return,
    };
    let prev = LAST_UNREAD_EMAILS.swap(unread, std::sync::atomic::Ordering::SeqCst);
    if prev >= 0 && unread > prev {
        let new = unread - prev;
        let body = if new == 1 { "You have 1 new email".to_string() } else { format!("You have {} new emails", new) };
        let _ = app.notification().builder().title("EvolveApp").body(body).show();
    }
}

#[tauri::command]
async fn save_tabs_via_content(app: tauri::AppHandle, tabs_json: String) -> Result<(), String> {
    // Validate JSON before injecting into JS to avoid eval errors on corrupt data.
    let _: serde_json::Value = serde_json::from_str(&tabs_json)
        .map_err(|_| "Invalid tabs JSON".to_string())?;

    // Send both overrides (visibility + sort) and custom_tabs so user-created
    // tabs survive reinstall. The server accepts both keys in the same POST.
    let js = format!(r#"
(function() {{
    var t = {};
    var ov = t.map(function(x,i){{return{{tab_id:x.id,hidden:!x.enabled,sort_order:i}};}});
    var ct = t.filter(function(x){{return x.custom||x.tier==='user';}});
    fetch('/api/v1/desktop/sidebar/user-overrides',{{
        method:'POST',
        headers:{{'Content-Type':'application/json'}},
        credentials:'include',
        body:JSON.stringify({{overrides:ov,custom_tabs:ct}})
    }}).catch(function(){{}});
}})();
"#, tabs_json);
    run_js(&app, "content", &js);
    Ok(())
}

static PARK: park::State = park::State::new();
static TIMING: timing::State = timing::State::new();
static LAUNCHED: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// Milliseconds since the app launched (the first call starts the clock; main() makes it the very first thing).
fn since_launch_ms() -> u64 {
    LAUNCHED.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

/// The two requests injected after an EIQ page is ready (task: slow Lab). Sent after a short delay so they do not compete with the page's own start-up requests; the sidebar tabs
/// are left out when they were answered in the last minute. Times the whole thing and reports it through log_page_timing.
const INJECT_TEMPLATE_JS: &str = r#"
(function() {
    setTimeout(async function() {
        if (!window.__TAURI_INTERNALS__ || !window.__evolveTimedFetch) return;
        var t0 = Date.now();
        if (__WANT_TABS__) {
            var d = await window.__evolveTimedFetch('sidebar-tabs', '/api/v1/desktop/sidebar/tabs');
            if (d && d.tabs) window.__TAURI_INTERNALS__.invoke('relay_tabs_to_sidebar', {tabsJson: JSON.stringify(d.tabs)});
        }
        var d2 = await window.__evolveTimedFetch('check-notifications', '/api/v1/desktop/check-notifications');
        if (d2) window.__TAURI_INTERNALS__.invoke('relay_badges_to_sidebar', {badgesJson: JSON.stringify(d2)});
        window.__TAURI_INTERNALS__.invoke('log_page_timing', {ms: Date.now() - t0, lab: __IS_LAB__}).catch(function() {});
    }, __DELAY_MS__);
})();
"#;

fn inject_script(want_tabs: bool, is_lab: bool) -> String {
    INJECT_TEMPLATE_JS
        .replace("__WANT_TABS__", if want_tabs { "true" } else { "false" })
        .replace("__IS_LAB__", if is_lab { "true" } else { "false" })
        .replace("__DELAY_MS__", &timing::INJECT_DELAY_MS.to_string())
}

/// The page's report of how long the injected requests took. Origin-guarded; the number is clamped; the line holds times only (no URLs, ids or personal data).
#[tauri::command]
async fn log_page_timing(webview: tauri::Webview, ms: i64, lab: bool) -> Result<(), String> {
    if !offline_cache::from_app_origin(&webview) {
        return Err("log_page_timing: not allowed from this page".to_string());
    }
    diag::log(&TIMING.finish(ms, lab));
    Ok(())
}

/// Mail Attach: open the OS file picker here and return only the files the person picks (name + base64). No path comes from the page and no dialog
/// permission is granted to the remote window (src/attach.rs). Origin-guarded like the other page commands.
#[tauri::command]
async fn pick_attachment_files(app: tauri::AppHandle, webview: tauri::Webview, multiple: bool, extensions: Vec<String>) -> Result<Vec<attach::Picked>, String> {
    use tauri_plugin_dialog::DialogExt;
    if !offline_cache::from_app_origin(&webview) {
        return Err("pick_attachment_files: not allowed from this page".to_string());
    }
    let exts = attach::clean_extensions(&extensions);
    let picked = tauri::async_runtime::spawn_blocking(move || {
        let mut b = app.dialog().file();
        if !exts.is_empty() {
            let refs: Vec<&str> = exts.iter().map(|s| s.as_str()).collect();
            b = b.add_filter("Allowed files", &refs);
        }
        if multiple {
            b.blocking_pick_files().unwrap_or_default().into_iter().filter_map(|p| p.into_path().ok()).collect::<Vec<_>>()
        } else {
            b.blocking_pick_file().and_then(|p| p.into_path().ok()).into_iter().collect::<Vec<_>>()
        }
    })
    .await
    .map_err(|e| e.to_string())?;
    if picked.is_empty() {
        return Ok(Vec::new()); // cancelled
    }
    tauri::async_runtime::spawn_blocking(move || attach::read_picked(&picked)).await.map_err(|e| e.to_string())?
}
static POLL: poll::State = poll::State::new();

/// Defines window.__evolveTimedFetch inside an EIQ page (idempotent). Every badge/tabs request goes through it: a 10 s abort (poll::TIMEOUT_MS), the duration and
/// outcome reported to Rust (`log_poll`) so slow or failed polls reach evolveapp.log and drive the back-off. It returns the parsed JSON, or null on any failure.
const POLL_HELPER_JS: &str = r#"
(function() {
    if (window.__evolveTimedFetch) return;
    window.__evolveTimedFetch = async function(endpoint, path) {
        var ctl = new AbortController();
        var t0 = performance.now();
        var timer = setTimeout(function() { ctl.abort(); }, 10000);
        var outcome = 'network', data = null;
        try {
            var r = await fetch(path, {credentials: 'include', signal: ctl.signal});
            if (r.status === 401 || (r.redirected && /\/login/.test(r.url))) { outcome = 'unauthorized'; }
            else if (!r.ok) { outcome = 'http'; }
            else {
                try { data = await r.json(); outcome = 'ok'; }
                catch (e) { outcome = (e && e.name === 'AbortError') ? 'timeout' : 'parse'; }
            }
        } catch (e) { outcome = (e && e.name === 'AbortError') ? 'timeout' : 'network'; }
        clearTimeout(timer);
        try { window.__TAURI_INTERNALS__.invoke('log_poll', {endpoint: endpoint, ms: Math.round(performance.now() - t0), outcome: outcome}).catch(function() {}); } catch (e) {}
        return outcome === 'ok' ? data : null;
    };
})();
"#;

/// The 60 s timer poll (one script, run by the Rust timer thread only when poll::State allows it).
const POLL_TICK_JS: &str = r#"
(async function() {
    if (!window.__TAURI_INTERNALS__ || !window.__evolveTimedFetch) return;
    // Only from an EIQ page: on an external custom-tab page a relative URL would hit that site instead.
    var h = location.hostname;
    if (h !== 'evolvepreneuriq.app' && !h.endsWith('.evolvepreneuriq.app')) return;
    var d = await window.__evolveTimedFetch('check-notifications', '/api/v1/desktop/check-notifications');
    if (d) window.__TAURI_INTERNALS__.invoke('relay_badges_to_sidebar', {badgesJson: JSON.stringify(d)});
})();
"#;

/// The page's report of one poll: allow-listed endpoint and outcome, clamped duration. Updates the back-off and logs slow or failed polls (no URLs, no response text).
#[tauri::command]
async fn log_poll(app: tauri::AppHandle, webview: tauri::Webview, endpoint: String, ms: i64, outcome: String) -> Result<(), String> {
    if !offline_cache::from_app_origin(&webview) {
        return Err("log_poll: not allowed from this page".to_string());
    }
    let (Some(endpoint), Some(outcome)) = (poll::sanitize_endpoint(&endpoint), poll::sanitize_outcome(&outcome)) else {
        return Err("log_poll: unknown endpoint or outcome".to_string());
    };
    let ms = poll::clamp_ms(ms);
    if outcome == "unauthorized" {
        // The server says the session is gone (EVO-BUG-20077): stop polling, show the sign-in page ONCE (never when already on a sign-in page), resume after the next success.
        if POLL.sign_out() {
            diag::log(&format!("poll {} unauthorized: polling paused until sign-in", endpoint));
            let on_sign_in = webview.url().map(|u| poll::is_sign_in_path(u.path())).unwrap_or(false);
            if !on_sign_in {
                nav_content(&app, &format!("{}/login", APP_URL));
            }
        }
        return Ok(());
    }
    let failures = POLL.finish(poll::now_secs(), outcome == "ok");
    if poll::is_loggable(ms, outcome) {
        diag::log(&poll::log_line(endpoint, ms, outcome, failures));
    }
    Ok(())
}

// =====================================================================
//  MAIN
// =====================================================================

/// Sends the content view to the tiny parked page when the window has been hidden long enough (task 5469). Skipped when media is playing in the page (a call or a video).
fn park_content(app: &tauri::AppHandle) {
    let Some(url) = app.get_webview("content").and_then(|w| w.url().ok()).map(|u| u.to_string()) else { return };
    if !park::is_restorable(&url) {
        return;
    }
    let Ok(target) = serde_json::to_string(park::PARK_URL) else { return };
    PARK.parked(url);
    diag::log("content parked (window hidden 10+ minutes)");
    run_js(app, "content", &format!(
        "(function(){{ var p=false; try{{ document.querySelectorAll('audio,video').forEach(function(m){{ if(!m.paused&&!m.ended) p=true; }}); }}catch(e){{}} if(!p) window.location.replace({target}); }})();"
    ));
}

/// The window is visible again: bring the saved page back if the content view is still on the parked page.
fn restore_parked(app: &tauri::AppHandle) {
    let on_park = app.get_webview("content").and_then(|w| w.url().ok()).map(|u| park::is_park_url(u.as_str())).unwrap_or(false);
    if let Some(url) = PARK.take_saved() {
        if on_park {
            diag::log("content restored (window shown)");
            TIMING.mark_after_park();
            nav_content(app, &url);
        }
    }
}

fn main() {
    let _ = since_launch_ms();
    tauri::Builder::default()
        .register_uri_scheme_protocol("evolve", |_ctx, request| {
            let path = request.uri().path().trim_start_matches('/');
            // In dev: read from src-tauri/assets/; in prod: same dir is bundled as resources
            let assets_dir = if cfg!(debug_assertions) {
                std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets")
            } else {
                // In production, assets are in the resource dir
                let exe = std::env::current_exe().unwrap_or_default();
                #[cfg(target_os = "macos")]
                let base = exe.parent().unwrap_or(&exe).parent().unwrap_or(&exe).join("Resources").join("assets");
                #[cfg(not(target_os = "macos"))]
                let base = exe.parent().unwrap_or(&exe).join("assets");
                base
            };
            let file_path = assets_dir.join(path);
            let assets_canonical = assets_dir.canonicalize().unwrap_or_else(|_| assets_dir.clone());
            match file_path.canonicalize() {
                Ok(canonical) if canonical.starts_with(&assets_canonical) => {
                    match fs::read(&canonical) {
                        Ok(data) => {
                            let mime = if path.ends_with(".html") { "text/html" }
                                else if path.ends_with(".js") { "application/javascript" }
                                else if path.ends_with(".css") { "text/css" }
                                else { "application/octet-stream" };
                            tauri::http::Response::builder()
                                .header("Content-Type", mime)
                                .body(data)
                                .unwrap()
                        }
                        Err(_) => {
                            tauri::http::Response::builder()
                                .status(404)
                                .body(b"Not Found".to_vec())
                                .unwrap()
                        }
                    }
                }
                _ => {
                    tauri::http::Response::builder()
                        .status(403)
                        .body(b"Forbidden".to_vec())
                        .unwrap()
                }
            }
        })
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_http::init())
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, _shortcut, event| {
                    if event.state() == tauri_plugin_global_shortcut::ShortcutState::Pressed {
                        open_quick_send(app);
                    }
                })
                .build(),
        )
        .invoke_handler(tauri::generate_handler![
            get_app_version,
            save_cached_tabs,
            load_cached_tabs,
            navigate_content,
            get_content_url,
            content_go_back,
            content_reload,
            toggle_sidebar_config,
            show_info_modal,
            check_for_updates,
            install_update,
            save_tabs_via_content,
            relay_tabs_to_sidebar,
            relay_badges_to_sidebar,
            relay_chat_unread,
            open_external_url,
            offline_cache::offline_cache_put,
            log_page_timing,
            offline_cache::offline_cache_get,
            offline_cache::offline_cache_clear,
            close_quick_send,
            log_poll,
            phone_app_qr,
            pick_attachment_files,
        ])
        .setup(|app| {
            // Log file + freeze watchdog first, so even a stuck start-up leaves a trace (docs: src/diag.rs).
            // Folder: macOS ~/Library/Logs/com.evolveapp.desktop, Windows %LOCALAPPDATA%\com.evolveapp.desktop\logs, Linux ~/.local/share/com.evolveapp.desktop/logs.
            let log_dir = app.path().app_log_dir().unwrap_or_else(|_| std::env::temp_dir().join("evolveapp-logs"));
            diag::init(log_dir);
            diag::log(&format!("start v{} {} {}", env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH));
            {
                let h = app.handle().clone();
                diag::start_watchdog(move |job| { let _ = h.run_on_main_thread(job); });
            }

            // Register PendingUpdate state once; mutated in place by both update paths.
            // manage() panics on a second call for the same type, so NEVER call it again.
            app.manage(PendingUpdate(std::sync::Mutex::new(None)));
            app.manage(SidebarExpanded(std::sync::atomic::AtomicBool::new(false)));

            // Create a bare Window (not WebviewWindow) so we can add multiple webviews.
            // visible(true) so the splash screen is immediately shown — previously the
            // window was hidden for up to 5 s while the remote app loaded, making the
            // dock bounce with nothing appearing (looked like a crash).
            let window = tauri::window::WindowBuilder::new(app, "main")
                .title("EvolveApp")
                .inner_size(1400.0, 900.0)
                .min_inner_size(1024.0, 600.0)
                .center()
                .build()?;
            TIMING.window_open(since_launch_ms());

            // Safety net: if we're still on the splash after 8 s (offline startup,
            // DNS failure, or eval error), force a navigation to the real app.
            // The window is already visible, so this only guards the infinite-splash
            // edge case — it is NOT the primary mechanism for leaving the splash.
            {
                let app_for_timeout = app.handle().clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(8));
                    if let Some(wv) = app_for_timeout.get_webview("content") {
                        if let Ok(url) = wv.url() {
                            if url.to_string().contains("splash.html") {
                                if let Ok(j) = serde_json::to_string(APP_URL) {
                                    // replace() removes splash from history so back button
                                    // can't loop the user back to the splash screen.
                                    let _ = wv.eval(&format!("window.location.replace({})", j));
                                }
                            }
                        }
                    }
                });
            }

            // Get logical size (physical / scale factor)
            let scale = window.scale_factor().unwrap_or(1.0);
            let phys = window.inner_size()?;
            let w = phys.width as f64 / scale;
            let h = phys.height as f64 / scale;

            // Sidebar webview — served via custom 'evolve' protocol so IPC works
            // in both dev and production mode. (WebviewUrl::App resolves to devUrl
            // in dev mode which is a remote server, and file:// has no IPC.)
            let sidebar_builder = tauri::webview::WebviewBuilder::new(
                "sidebar",
                WebviewUrl::CustomProtocol("evolve://localhost/sidebar.html".parse().unwrap()),
            );

            let _sidebar = window.add_child(
                sidebar_builder,
                tauri::LogicalPosition::new(0.0, 0.0),
                tauri::LogicalSize::new(SIDEBAR_WIDTH, h),
            )?;

            // Content webview — starts on splash.html (served via the evolve://
            // custom scheme). on_page_load fires when splash finishes rendering
            // and immediately navigates to APP_URL, so the user sees the splash
            // for only the brief moment it takes WKWebView to process the local HTML.
            // on_page_load must be set on the builder BEFORE add_child().
            let app_handle = app.handle().clone();
            let content_builder = tauri::webview::WebviewBuilder::new(
                "content",
                WebviewUrl::CustomProtocol("evolve://localhost/splash.html".parse().unwrap()),
            )
            .user_agent(&format!("EvolveApp/{} Tauri/2", env!("CARGO_PKG_VERSION")))
            .background_color(tauri::window::Color(15, 15, 25, 255))
            .on_page_load(move |webview, payload| {
                let url_str = payload.url().to_string();
                match payload.event() {
                    PageLoadEvent::Started => {
                        println!("[page-load] Started: {}", url_str);
                        diag::crumb(&format!("page-load started {}", host_path(payload.url())));
                        emit_sidebar(&app_handle, "content-loading", true);
                        TIMING.page_started(since_launch_ms());
                        return;
                    }
                    PageLoadEvent::Finished => {
                        println!("[page-load] Finished: {}", url_str);
                        diag::crumb(&format!("page-load finished {}", host_path(payload.url())));
                        emit_sidebar(&app_handle, "content-loaded", true);
                        sync_layout(&app_handle);
                    }
                    _ => return,
                }

                // Splash finished rendering — navigate to the real app.
                // Return early so the tab-fetch / interceptor injections below
                // don't run on the splash page (they'd hit wrong origins).
                if url_str.contains("splash.html") {
                    if let Ok(j) = serde_json::to_string(APP_URL) {
                        // replace() removes the splash entry from the browser history stack
                        // so history.back() from the first app page doesn't loop back to
                        // the splash screen (which would re-trigger this handler, creating
                        // an infinite flash cycle and growing the history on every back click).
                        let _ = webview.eval(&format!("window.location.replace({})", j));
                    }
                    return;
                }

                // The parked page (task 5469) loads while the window is hidden: it must not show the window or touch the sidebar.
                if park::is_park_url(&url_str) {
                    return;
                }

                // Ensure the window is visible (harmless if already shown)
                if let Some(win) = app_handle.get_window("main") {
                    let _ = win.show();
                }

                // Emit URL to sidebar for active tab highlighting
                if let Ok(url) = webview.url() {
                    emit_sidebar(&app_handle, "content-navigated", url.to_string());
                }

                // Determine if this is an app page. External custom-tab pages must
                // not receive the tabs/badge injection (wrong relative URL origin)
                // and must not receive the external-link interceptor (it would catch
                // all clicks on the external site and open them in the system browser,
                // making the site completely non-navigable inside the content webview).
                // 2.4.30: the HOST must match exactly (src/hosts.rs); the messenger host counts too while hosts::MESSAGER_HOST_PAGES is on.
                let is_app_page = hosts::is_app_page(&url_str);

                if is_app_page {
                    if hosts::PAGE_UNREAD_LISTENER {
                        let _ = webview.eval(CHAT_UNREAD_JS);
                    }
                    // Tiny injection: fetch tabs + badges via Tauri commands (not plugin:event|emit)
                    let _ = webview.eval(POLL_HELPER_JS);
                    TIMING.page_ready(since_launch_ms());
                    let want_tabs = TIMING.tabs_due(poll::now_secs());
                    let _ = webview.eval(&inject_script(want_tabs, timing::is_lab_path(payload.url().path())));

                    // External-link interceptor: open target="_blank" and cross-origin
                    // links in the system browser. Without this, WKWebView/WebView2
                    // silently drops every target="_blank" click — the link just does nothing.
                    // Injected ONLY on app pages: on a third-party custom-tab page the
                    // interceptor would classify all of that site's own links as "external"
                    // (they're not evolvepreneuriq.app) and open every click in the system
                    // browser, making the external site completely non-navigable.
                    let _ = webview.eval(r#"
                        (function() {
                            if (window.__evolve_ext_links_hooked__) return;
                            window.__evolve_ext_links_hooked__ = true;
                            document.addEventListener('click', function(e) {
                                var el = e.target;
                                while (el && el.tagName !== 'A') el = el.parentElement;
                                if (!el || !el.href) return;
                                var href = el.href;
                                try {
                                    var u = new URL(href);
                                    var isInternal = u.hostname === 'evolvepreneuriq.app'
                                        || u.hostname.endsWith('.evolvepreneuriq.app');
                                    var isBlank = el.target === '_blank';
                                    if (!isInternal || isBlank) {
                                        if (u.protocol === 'https:' || u.protocol === 'http:' || u.protocol === 'mailto:') {
                                            e.preventDefault();
                                            window.__TAURI_INTERNALS__.invoke('open_external_url', {url: href});
                                        }
                                    }
                                } catch(_) {}
                            }, true);
                        })();
                    "#);
                }
            });

            let _content = window.add_child(
                content_builder,
                tauri::LogicalPosition::new(SIDEBAR_WIDTH, 0.0),
                tauri::LogicalSize::new(w - SIDEBAR_WIDTH, h),
            )?;

            // Window event handler — resize + close
            let app_handle2 = app.handle().clone();
            let window_clone = window.clone();
            window.on_window_event(move |event| {
                match event {
                    // Close button (red X) hides the window; the process stays alive
                    // so the tray icon remains usable. Cmd+Q and tray > Quit call
                    // app.exit(0) which bypasses CloseRequested and actually quits.
                    tauri::WindowEvent::CloseRequested { api, .. } => {
                        // EVO-BUG-21122 (John 4 Dec): X quits by default; only a saved "tray" choice keeps the app running.
                        let keep = app_handle2.path().app_data_dir().map(|d| close_behavior::read(&d) == close_behavior::CloseBehavior::KeepInTray).unwrap_or(false);
                        if keep {
                            api.prevent_close();
                            PARK.hidden(poll::now_secs());
                            if let Some(win) = app_handle2.get_window("main") {
                                let _ = win.hide();
                            }
                        } else {
                            app_handle2.exit(0);
                        }
                    }
                    // The window came to the front (from the tray, minimised, another app): ask the update
                    // thread to check now, at most once per 10 minutes.
                    tauri::WindowEvent::Focused(false) => diag::crumb("window lost focus"),
                    tauri::WindowEvent::Focused(true) => {
                        diag::crumb("window focused");
                        sync_layout(&app_handle2);
                        PARK.shown();
                        restore_parked(&app_handle2);
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        let last = LAST_FOCUS_UPDATE_CHECK.load(std::sync::atomic::Ordering::SeqCst);
                        if now.saturating_sub(last) >= 10 * 60 {
                            LAST_FOCUS_UPDATE_CHECK.store(now, std::sync::atomic::Ordering::SeqCst);
                            UPDATE_CHECK_NOW.store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                    }
                    tauri::WindowEvent::Resized(_) | tauri::WindowEvent::ScaleFactorChanged { .. } => sync_layout(&app_handle2),
                    _ => {}
                }
            });

            // --- Deep link handler ---
            #[cfg(desktop)]
            {
                use tauri_plugin_deep_link::DeepLinkExt;
                let handle = app.handle().clone();
                app.deep_link().on_open_url(move |event| {
                    for url in event.urls() {
                        // url.path() gives just the path component, independent of the
                        // host. strip_prefix("evolveapp://") would leave the host in the
                        // result: "evolveapp://localhost/dashboard" → "localhost/dashboard"
                        // → "/localhost/dashboard" → 404. url.path() always gives "/dashboard".
                        let mut target = url.path().to_string();
                        if let Some(q) = url.query() {
                            target.push('?');
                            target.push_str(q);
                        }
                        nav_content(&handle, &format!("{}{}", APP_URL, target));
                        if let Some(win) = handle.get_window("main") {
                            let _ = win.show();
                            let _ = win.set_focus();
                        }
                    }
                });
            }

            // --- Auto-update check ---
            // First check 5s after startup, then every 30 minutes while the app
            // runs (and when the window is focused, at most every 10 minutes; was
            // every 6 hours, which looked like "only offers updates at startup").
            // Without the periodic re-check, users who never quit the
            // app (= most users) would never see new versions, because Tauri's
            // updater.check() only runs when explicitly called. v2.4.7 made
            // that one-shot-at-startup pattern visible (john@evolvepreneur
            // ran v2.4.6 for weeks across multiple releases without seeing
            // a single modal — 2026-05-21).
            //
            // Per-version dedup: if we've already shown the modal for version
            // X this session, don't re-spam every 6 hours. Only re-pop when
            // the available version changes (new release) or the user has
            // explicitly dismissed-and-now-time-passed-and-newer-release.
            {
                let handle = app.handle().clone();
                std::thread::spawn(move || {
                    let mut last_shown_version: Option<String> = None;
                    let mut first_check = true;
                    loop {
                        // 5 s after startup, then every 30 minutes, or sooner when the window is brought
                        // back to the front (UPDATE_CHECK_NOW, set by the Focused event below). Sleeps in
                        // 5 s slices so a focus request is picked up quickly.
                        let wait_secs: u64 = if first_check { 5 } else { 30 * 60 };
                        first_check = false;
                        let mut slept: u64 = 0;
                        while slept < wait_secs {
                            std::thread::sleep(std::time::Duration::from_secs(5));
                            slept += 5;
                            if UPDATE_CHECK_NOW.swap(false, std::sync::atomic::Ordering::SeqCst) {
                                break;
                            }
                        }

                        let handle_inner = handle.clone();
                        let already_shown = last_shown_version.clone();
                        diag::crumb("update check started");
                        let update_started = std::time::Instant::now();
                        let result: Option<String> = tauri::async_runtime::block_on(async move {
                            let updater = match handle_inner.updater() {
                                Ok(u) => u,
                                Err(_) => return None,
                            };
                            match updater.check().await {
                                Ok(Some(update)) => {
                                    let version = update.version.clone();
                                    // Skip re-showing the same version's modal.
                                    if already_shown.as_deref() == Some(version.as_str()) {
                                        return None;
                                    }
                                    let body = update.body.clone().unwrap_or_default();
                                    let ver_json = serde_json::to_string(&version).unwrap_or_else(|_| "\"\"".to_string());
                                    let notes_json = serde_json::to_string(&body).unwrap_or_else(|_| "\"\"".to_string());

                                    // Sidebar version label: set innerHTML to only the static
                                    // SVG arrow, then prepend the version as a safe text node
                                    // so version string is never parsed as HTML markup.
                                    let sidebar_js = format!(
                                        "var _v={ver_json};var lbl=document.getElementById('version-label');lbl.innerHTML='<svg style=\"display:inline-block;vertical-align:middle;width:11px;height:11px;margin-left:3px;color:#ef4444\" xmlns=\"http://www.w3.org/2000/svg\" fill=\"none\" viewBox=\"0 0 24 24\" stroke-width=\"2.5\" stroke=\"currentColor\"><path stroke-linecap=\"round\" stroke-linejoin=\"round\" d=\"m4.5 15.75 7.5-7.5 7.5 7.5\"/></svg>';lbl.insertBefore(document.createTextNode('v'+_v+' '),lbl.firstChild);document.getElementById('btn-info').title='Update available: v'+_v;",
                                        ver_json = ver_json
                                    );
                                    run_js(&handle_inner, "sidebar", &sidebar_js);

                                    // Show update modal in content webview.
                                    // _v and _n are JSON-encoded; textContent is used for both
                                    // after appendChild so no server text is parsed as HTML.
                                    let modal_js = format!(
                                        r##"
(function() {{
  var _v={ver_json}; var _n={notes_json};
  if (document.getElementById('evolve-update-modal')) document.getElementById('evolve-update-modal').remove();
  var o = document.createElement('div');
  o.id = 'evolve-update-modal';
  o.style.cssText = 'position:fixed;inset:0;z-index:99999;display:flex;align-items:center;justify-content:center;background:rgba(0,0,0,0.5);font-family:system-ui,-apple-system,sans-serif;';
  o.innerHTML = '<div style="background:#1e1e2e;border:1px solid rgba(255,255,255,0.1);border-radius:16px;padding:32px;min-width:380px;max-width:460px;color:#fff;box-shadow:0 20px 60px rgba(0,0,0,0.5);position:relative;">'
    + '<div style="font-size:18px;font-weight:600;margin-bottom:6px;">Update Available</div>'
    + '<div id="evolve-update-ver-line" style="font-size:13px;color:rgba(255,255,255,0.5);margin-bottom:16px;"></div>'
    + '<div id="evolve-update-notes" style="background:rgba(255,255,255,0.05);border-radius:10px;padding:12px;font-size:12px;color:rgba(255,255,255,0.6);margin-bottom:16px;max-height:120px;overflow-y:auto;white-space:pre-wrap;"></div>'
    + '<div id="evolve-update-progress" style="display:none;margin-bottom:16px;">'
    + '<div style="font-size:12px;color:rgba(255,255,255,0.5);margin-bottom:6px;" id="evolve-update-status">Downloading...</div>'
    + '<div style="height:6px;background:rgba(255,255,255,0.1);border-radius:3px;overflow:hidden;"><div id="evolve-update-bar" style="height:100%;background:#3b82f6;border-radius:3px;width:0%;transition:width 0.3s;"></div></div>'
    + '</div>'
    + '<div style="display:flex;gap:10px;">'
    + '<button id="evolve-update-install" style="flex:1;padding:10px;border-radius:10px;border:none;background:#3b82f6;color:#fff;font-size:13px;font-weight:500;cursor:pointer;font-family:system-ui;">Install &amp; Restart</button>'
    + '<button id="evolve-update-later" style="flex:1;padding:10px;border-radius:10px;border:1px solid rgba(255,255,255,0.15);background:none;color:rgba(255,255,255,0.6);font-size:13px;cursor:pointer;font-family:system-ui;">Later</button>'
    + '</div></div>';
  document.body.appendChild(o);
  document.getElementById('evolve-update-ver-line').textContent = 'Version ' + _v + ' is ready to install';
  document.getElementById('evolve-update-notes').textContent = _n;
  o.onclick = function(e) {{ if (e.target === o) o.remove(); }};
  document.getElementById('evolve-update-later').onclick = function() {{ o.remove(); }};
  document.getElementById('evolve-update-install').onclick = function() {{
    document.getElementById('evolve-update-install').disabled = true;
    document.getElementById('evolve-update-install').textContent = 'Downloading...';
    document.getElementById('evolve-update-install').style.opacity = '0.6';
    document.getElementById('evolve-update-later').style.display = 'none';
    document.getElementById('evolve-update-progress').style.display = 'block';
    o.onclick = null;
    window.__TAURI_INTERNALS__.invoke('install_update').catch(function(err) {{
      var em = String(err || ''); var ek = em.split('|')[0];
      var texts = {{
        network: 'Could not download the update — check your internet connection and try again.',
        signature: 'The update failed its security check. Download the app again from evolvepreneuriq.app/download.',
        install: 'The update downloaded but could not be installed. On a Mac, make sure EvolveApp is in the Applications folder (not running from the disk image or Downloads). Details are in the log (tray menu, Open log folder).',
        consumed: 'The update was already used — press Try Again.'
      }};
      document.getElementById('evolve-update-status').textContent = texts[ek] || ('Update failed: ' + em.slice(0, 160));
      document.getElementById('evolve-update-install').textContent = 'Try Again';
      document.getElementById('evolve-update-install').style.opacity = '';
      document.getElementById('evolve-update-install').disabled = false;
      document.getElementById('evolve-update-install').onclick = function() {{
        o.remove();
        window.__TAURI_INTERNALS__.invoke('check_for_updates');
      }};
      document.getElementById('evolve-update-later').style.display = '';
      o.onclick = function(e) {{ if (e.target === o) o.remove(); }};
    }});
  }};
}})();
"##,
                                        ver_json = ver_json,
                                        notes_json = notes_json
                                    );
                                    run_js(&handle_inner, "content", &modal_js);

                                    *handle_inner.state::<PendingUpdate>().0.lock().unwrap() = Some(update);
                                    Some(version)
                                }
                                _ => None,
                            }
                        });
                        diag::log(&format!("update check finished in {} ms: {}", update_started.elapsed().as_millis(), result.as_deref().unwrap_or("nothing new to show")));
                        if let Some(v) = result {
                            last_shown_version = Some(v);
                        }
                    }
                });
            }

            // --- Periodic badge polling ---
            // Badges update on every page navigation via the on_page_load injection,
            // but if the user stays on one page the counts go stale. A setInterval
            // injected into the content webview resets on every full navigation (new
            // window context), so multiple intervals stack up. Running the poll from
            // Rust gives a single stable timer regardless of navigation history.
            {
                let badge_handle = app.handle().clone();
                std::thread::spawn(move || {
                    loop {
                        std::thread::sleep(std::time::Duration::from_secs(poll::BASE_SECS));
                        if PARK.due(poll::now_secs()) {
                            park_content(&badge_handle);
                        } else if !PARK.is_hidden() {
                            restore_parked(&badge_handle);
                        }
                        // Never two polls at once, and back off after failures (task 5395): poll::State decides.
                        if !POLL.try_start(poll::now_secs()) {
                            diag::crumb("badge poll skipped (previous still running or backing off)");
                            continue;
                        }
                        run_js(&badge_handle, "content", POLL_HELPER_JS);
                        run_js(&badge_handle, "content", POLL_TICK_JS);
                    }
                });
            }

            // --- Memory sample, once a minute, into evolveapp.log (task 5469) ---
            {
                let mem_handle = app.handle().clone();
                std::thread::spawn(move || loop {
                    std::thread::sleep(std::time::Duration::from_secs(memlog::EVERY_SECS));
                    let parked = mem_handle.get_webview("content").and_then(|w| w.url().ok()).map(|u| park::is_park_url(u.as_str())).unwrap_or(false);
                    diag::log(&memlog::log_line(memlog::app_rss_kb(), memlog::webview_procs(), parked, PARK.is_hidden()));
                });
            }

            // macOS: install native menu bar submenus.
            //
            // The first submenu MUST be the app name menu — macOS renders it in
            // the first slot (where "EvolveApp" should appear). Without it, macOS
            // puts "Edit" there, which is a HIG violation: Cmd+Q has no menu entry,
            // "Hide EvolveApp" (Cmd+H) is absent, and the menu bar looks wrong.
            //
            // The Edit submenu is required so WKWebView routes Cmd+C/V/X/Z to the
            // content webview; without it, macOS intercepts those keystrokes at the
            // OS level and they never fire DOM paste/copy events inside the webview.
            #[cfg(target_os = "macos")]
            {
                let h = app.handle().clone();
                let app_menu = Submenu::with_items(&h, "EvolveApp", true, &[
                    &PredefinedMenuItem::hide(&h, None)?,
                    &PredefinedMenuItem::hide_others(&h, None)?,
                    &PredefinedMenuItem::show_all(&h, None)?,
                    &PredefinedMenuItem::separator(&h)?,
                    &PredefinedMenuItem::quit(&h, None)?,
                ])?;
                let edit = Submenu::with_items(&h, "Edit", true, &[
                    &PredefinedMenuItem::undo(&h, None)?,
                    &PredefinedMenuItem::redo(&h, None)?,
                    &PredefinedMenuItem::separator(&h)?,
                    &PredefinedMenuItem::cut(&h, None)?,
                    &PredefinedMenuItem::copy(&h, None)?,
                    &PredefinedMenuItem::paste(&h, None)?,
                    &PredefinedMenuItem::separator(&h)?,
                    &PredefinedMenuItem::select_all(&h, None)?,
                ])?;
                app.set_menu(Menu::with_items(&h, &[&app_menu, &edit])?)?;
            }

            // --- System tray ---
            let menu = build_tray_menu(&app.handle().clone(), &[])?;

            let _tray = TrayIconBuilder::with_id("main")
                .icon(app.default_window_icon().unwrap().clone())
                .menu(&menu)
                .tooltip("EvolveApp")
                .on_menu_event(|app, event| {
                    // "lab:<runner uuid>:<tab uuid>" = a Lab tab that needs you (ids are checked).
                    if let Some(rest) = event.id.as_ref().strip_prefix("lab:") {
                        let mut parts = rest.splitn(2, ':');
                        let (r, t) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
                        if is_uuid(r) && is_uuid(t) {
                            nav_content(app, &format!("{}/admin/lab#runner={}&tab={}", APP_URL, r, t));
                            if let Some(win) = app.get_window("main") { let _ = win.show(); let _ = win.set_focus(); }
                        }
                        return;
                    }
                    let path = match event.id.as_ref() {
                        "lab_home" => "/admin/lab",
                        "email" => "/email-manager", "chat" => "/chat", "docs" => "/evolve-docs",
                        "va" => "/workspace/va", "dashboard" => "/dashboard",
                        "crm" => "/crm-marketing/contacts", "calendar" => "/evolvemeet",
                        "books" => "/books/my-books",
                        "clear_session" => "/tenant/reset-session",
                        "quit" => { app.exit(0); return; }
                        "open_logs" => { open_log_folder(); return; }
                        "phone_qr" => {
                            if let Some(win) = app.get_window("main") { let _ = win.show(); let _ = win.set_focus(); }
                            info_modal(app, true);
                            return;
                        }
                        _ => return,
                    };
                    nav_content(app, &format!("{}{}", APP_URL, path));
                    if let Some(win) = app.get_window("main") { let _ = win.show(); let _ = win.set_focus(); }
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                        if let Some(win) = tray.app_handle().get_window("main") { let _ = win.show(); let _ = win.set_focus(); }
                    }
                })
                .build(app)?;

            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running EvolveApp");
}
