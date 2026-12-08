// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod cdp_net;
mod copilot;
mod crew_export;
mod crew_model;
mod edge_window;
mod feedback;
mod presence;
mod crews;
mod powerbi;
mod safety_focus;
mod submission_log;
pub(crate) use edge_window::{is_sign_in_url, may_show_sign_in, set_screen_size, small_window_args, SignInWatch, HIDDEN_SIGN_IN_GRACE, PROMPT_SIGN_IN_GRACE, SMALL_PAGE, SMALL_SCALE};
mod powerbi_dsr;

use headless_chrome::Browser;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::os::windows::process::CommandExt;
use std::thread;
use std::time::Duration;

// Bump this ONLY when the ROAM form or the warmup logic changes and users
// must re-run first-time setup. Normal app updates skip the warmup.
const WARMUP_REVISION: &str = "0.4.10";
use tauri::{Emitter, Listener, LogicalSize, Manager, State};

/// Kill only Edge processes that were launched with the given profile directory.
/// This avoids closing the user's personal browser windows.
///
/// Uses two matching strategies in case CommandLine is hidden by AV/policy:
///   1) CommandLine contains the profile path (preferred)
///   2) ExecutablePath under the Edge install dir AND CommandLine present
///      with our profile identifier "com.roamlogger.dev"
///
/// After killing, waits up to 5 seconds for processes to actually exit before
/// returning, so callers can safely proceed to spawn a new Edge instance.
fn kill_edge_by_profile(profile_dir: &std::path::Path) {
    let profile_str = profile_dir.display().to_string().replace('\\', "\\\\");
    let ps_script = format!(
        r#"
        $procs = Get-CimInstance Win32_Process -Filter "name='msedge.exe'" |
            Where-Object {{ $_.CommandLine -like '*{}*' -or $_.CommandLine -like '*com.roamlogger.dev*' }};
        foreach ($p in $procs) {{
            try {{ Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue }} catch {{}}
        }}
        for ($i = 0; $i -lt 10; $i++) {{
            $still = Get-CimInstance Win32_Process -Filter "name='msedge.exe'" |
                Where-Object {{ $_.CommandLine -like '*{}*' -or $_.CommandLine -like '*com.roamlogger.dev*' }};
            if (-not $still) {{ break }}
            Start-Sleep -Milliseconds 500
        }}
        "#,
        profile_str, profile_str
    );
    let _ = std::process::Command::new("powershell")
        .args(&["-NoProfile", "-NonInteractive", "-Command", &ps_script])
        .creation_flags(0x08000000)
        .output();
}

/// Best-effort: kill any Edge processes that look like they were spawned by
/// a previous run of this app, so a fresh launch is not blocked by a zombie
/// holding the profile lock. Called once at app startup.
fn kill_zombie_roam_edges() {
    let ps_script = r#"
        Get-CimInstance Win32_Process -Filter "name='msedge.exe'" |
            Where-Object { $_.CommandLine -like '*com.roamlogger.dev*' } |
            ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
    "#;
    let _ = std::process::Command::new("powershell")
        .args(&["-NoProfile", "-NonInteractive", "-Command", ps_script])
        .creation_flags(0x08000000)
        .output();
}

/// Every submission starts from the same clean state: Edge must not reopen
/// the previous run's tabs (it does after being force-closed), so the files
/// it restores a session from are removed before each launch, and the
/// profile is marked as having exited cleanly. Sign-in cookies stay.
fn clear_edge_session_restore(user_data_dir: &std::path::Path) {
    let default = user_data_dir.join("Default");
    let _ = std::fs::remove_dir_all(default.join("Sessions"));
    for f in ["Current Session", "Current Tabs", "Last Session", "Last Tabs"] {
        let _ = std::fs::remove_file(default.join(f));
    }
    let prefs = default.join("Preferences");
    if let Ok(content) = std::fs::read_to_string(&prefs) {
        let cleaned = content
            .replace("\"exit_type\":\"Crashed\"", "\"exit_type\":\"Normal\"")
            .replace("\"exited_cleanly\":false", "\"exited_cleanly\":true");
        if cleaned != content {
            let _ = std::fs::write(&prefs, cleaned);
        }
    }
}

/// Ends a submission run the same way every time, so the next one starts
/// like the first: clears what the ROAM pages stored in the browser (form
/// state, cached app data; not the sign-in cookies), lets a confirmed save
/// settle, closes Edge properly (so it doesn't count as a crash), and only
/// then makes sure no Edge process is left.
fn finish_edge_run(browser: Browser, tab: &headless_chrome::Tab, user_data_dir: &std::path::Path, settle: Duration) {
    if !settle.is_zero() {
        thread::sleep(settle);
    }
    let origins = tab
        .evaluate(
            r#"JSON.stringify((() => {
                const o = new Set([location.origin]);
                const f = document.querySelector('#e360Frame');
                try { if (f && f.src) o.add(new URL(f.src, location.href).origin); } catch (e) {}
                try { if (f && f.contentWindow) o.add(f.contentWindow.location.origin); } catch (e) {}
                return [...o].filter(x => /^https?:/.test(x));
            })())"#,
            false,
        )
        .ok()
        .and_then(|r| r.value)
        .and_then(|v| v.as_str().and_then(|t| serde_json::from_str::<Vec<String>>(t).ok()))
        .unwrap_or_default();
    for origin in &origins {
        let _ = tab.call_method(headless_chrome::protocol::cdp::Storage::ClearDataForOrigin {
            origin: origin.clone(),
            storage_Types: "local_storage,session_storage,indexeddb,cache_storage,service_workers,websql,file_systems".to_string(),
        });
    }
    // SAP's server session cookie (SAP_SESSIONID_*): a force-closed run can
    // leave that session half open on the server, and the next run would
    // reuse it. Without it ROAM starts a new session through the normal
    // single sign-on; the sign-in cookies themselves stay.
    let stale: Vec<headless_chrome::protocol::cdp::Network::DeleteCookies> = tab
        .get_cookies()
        .unwrap_or_default()
        .into_iter()
        .filter(|c| c.name.starts_with("SAP_SESSIONID") || c.name == "sap-contextid")
        .map(|c| headless_chrome::protocol::cdp::Network::DeleteCookies {
            name: c.name,
            url: None,
            domain: Some(c.domain),
            path: Some(c.path),
            partition_key: None,
        })
        .collect();
    let session_cookies = stale.len();
    if !stale.is_empty() {
        let _ = tab.delete_cookies(stale);
    }
    submission_log::note(&format!(
        "Cleaned up for the next submission (site data cleared for {} origin(s), {} SAP session cookie(s) removed)",
        origins.len(),
        session_cookies
    ));
    let _ = tab.call_method(headless_chrome::protocol::cdp::Browser::Close(None));
    thread::sleep(Duration::from_millis(1500));
    drop(browser);
    kill_edge_by_profile(user_data_dir);
    clear_edge_session_restore(user_data_dir);
}

/// Kill a specific process and its entire child tree by PID.
fn kill_process_tree(pid: u32) {
    let _ = std::process::Command::new("taskkill")
        .args(&["/PID", &pid.to_string(), "/F", "/T"])
        .creation_flags(0x08000000)
        .output();
}

/// Read the ROAM form URL and auth whitelist pattern from the cached project
/// data file (written by fetch_project_data on app launch). Returns generic
/// placeholders if the cache is missing - which would never happen in normal
/// operation but lets the binary contain no Hatch-specific URLs.
fn get_roam_config(app_handle: &tauri::AppHandle) -> (String, String) {
    let cache_path = app_handle
        .path()
        .app_data_dir()
        .ok()
        .map(|p| p.join("project-data-cache.json"));
    if let Some(p) = cache_path {
        if let Ok(s) = std::fs::read_to_string(&p) {
            if let Ok(d) = serde_json::from_str::<ProjectData>(&s) {
                let url = d.roam_form_url.unwrap_or_else(|| "https://example.invalid/form".to_string());
                let wl = d.roam_auth_whitelist.unwrap_or_else(|| "*example*".to_string());
                return (url, wl);
            }
        }
    }
    ("https://example.invalid/form".to_string(), "*example*".to_string())
}

/// Close the activation browser cleanly and reset Edge crash flags
/// so the next launch does not show a "Session Restore" prompt.
fn cleanup_activation_browser(child_pid: u32, user_data_dir: &std::path::Path) {
    kill_process_tree(child_pid);
    kill_edge_by_profile(user_data_dir);
    thread::sleep(Duration::from_secs(1));
    let session_file = user_data_dir.join("Default").join("Preferences");
    if session_file.exists() {
        if let Ok(content) = std::fs::read_to_string(&session_file) {
            let cleaned = content.replace("\"exit_type\":\"Crashed\"", "\"exit_type\":\"Normal\"");
            let _ = std::fs::write(&session_file, cleaned);
        }
    }
}

#[tauri::command]
async fn cancel_submission(state: State<'_, CancellationState>) -> Result<(), String> {
    state.0.store(true, Ordering::SeqCst);
    Ok(())
}

#[tauri::command]
async fn activate_handshake(
    app_handle: tauri::AppHandle,
) -> Result<String, String> {
    let _ = app_handle.emit("activation-debug", "Activation debug: Rust command reached.");

    // Determine Edge executable path
    let edge_path =
        std::path::PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe");
    let edge_path_exists = edge_path.exists();
    let _ = app_handle.emit(
        "activation-debug",
        format!(
            "Activation debug: Edge path checked. Exists: {}",
            edge_path_exists
        ),
    );

    let edge_exe = if edge_path_exists {
        edge_path
    } else {
        std::path::PathBuf::from("msedge.exe")
    };

    // Use the shared edge_profile so auth tokens are available for submit_observation
    let user_data_dir = app_handle
        .path()
        .app_data_dir()
        .map(|p| p.join("edge_profile"))
        .map_err(|e| format!("Failed to get app data dir: {}", e))?;
    let _ = std::fs::create_dir_all(&user_data_dir);

    // Kill only Edge processes using our profile (not the user's personal browser)
    let _ = app_handle.emit(
        "activation-debug",
        "Activation debug: killing any Edge processes using our profile.",
    );
    kill_edge_by_profile(&user_data_dir);
    thread::sleep(Duration::from_secs(2));
    let _ = app_handle.emit(
        "activation-debug",
        format!(
            "Activation debug: using shared Edge profile at {}",
            user_data_dir.display()
        ),
    );

    // Launch Edge directly using std::process::Command.
    // This bypasses headless_chrome::Browser::new() which hangs when the
    // corporate-managed SharePoint start page blocks the DevTools WebSocket.
    // The ROAM URL is passed as a positional argument so Edge opens it directly.
    // The --auth-server-whitelist flags ensure NTLM tokens are cached in the profile.
    let _ = app_handle.emit(
        "activation-debug",
        "Activation debug: launching Edge directly with ROAM URL.",
    );

    // Clear any stale DevToolsActivePort file BEFORE launching Edge, so the
    // port file we read after launch is the one Edge just wrote (not a leftover
    // from a previous crashed run, and not the one we accidentally delete after
    // Edge has already written it).
    let devtools_file = user_data_dir.join("DevToolsActivePort");
    let _ = std::fs::remove_file(&devtools_file);

    let (roam_url, roam_whitelist) = get_roam_config(&app_handle);

    let user_data_arg = format!("--user-data-dir={}", user_data_dir.display());
    let child = std::process::Command::new(&edge_exe)
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-popup-blocking")
        .arg("--disable-extensions")
        .arg("--disable-session-crashed-bubble")
        .arg("--no-restore-state-check")
        .arg("--disable-features=InfiniteSessionRestore")
        .arg(format!("--auth-server-whitelist={}", roam_whitelist))
        .arg(format!("--auth-negotiate-delegate-whitelist={}", roam_whitelist))
        .arg(&user_data_arg)
        .arg("--remote-debugging-port=0")
        .args(small_window_args(SMALL_PAGE, SMALL_SCALE))
        .arg(&roam_url)
        .spawn()
        .map_err(|e| format!("Failed to launch Edge browser: {}. Make sure Edge is installed and not blocked by Group Policy or antivirus.", e))?;

    let child_pid = child.id();
    let _ = app_handle.emit(
        "activation-debug",
        format!(
            "Activation debug: Edge launched with PID {}. Waiting for ROAM authentication...",
            child_pid
        ),
    );

    // Wait for the page to load and NTLM auth tokens to be cached.
    // The corporate start page may also load alongside ROAM — that's fine.
    // Wait for Edge to expose its DevTools port (auto-assigned because we used port=0).
    // If the port never appears, Edge crashed or remote debugging is blocked.
    let mut ws_url: Option<String> = None;
    for _ in 0..45 {
        if let Ok(content) = std::fs::read_to_string(&devtools_file) {
            let lines: Vec<&str> = content.lines().collect();
            if lines.len() >= 2 {
                ws_url = Some(format!("ws://127.0.0.1:{}{}", lines[0].trim(), lines[1].trim()));
                break;
            }
        }
        thread::sleep(Duration::from_secs(1));
    }

    let ws_url = match ws_url {
        Some(url) => url,
        None => {
            cleanup_activation_browser(child_pid, &user_data_dir);
            return Err("Edge launched but did not expose a DevTools port within 45 seconds. The Edge process may have crashed during first-run setup. Please retry; if it keeps failing on a clean install, try deleting the edge_profile folder under %APPDATA%\\com.roamlogger.dev and retry.".to_string());
        }
    };

    let _ = app_handle.emit(
        "activation-debug",
        "Connected to Edge DevTools. Verifying ROAM authentication...",
    );

    let browser = match Browser::connect(ws_url) {
        Ok(b) => b,
        Err(e) => {
            cleanup_activation_browser(child_pid, &user_data_dir);
            return Err(format!("Connected to Edge but the DevTools WebSocket handshake failed: {}. Please retry; if it keeps failing, restart your machine.", e));
        }
    };

    // Actively poll for the ROAM form iframe to appear. This is the real proof
    // that NTLM auth succeeded and the page rendered. We wait up to 90 seconds
    // so the user has time to complete SSO / MFA prompts.
    let mut auth_verified = false;
    let mut roam_error_seen = false;
    let mut last_url = String::from("(no ROAM tab opened yet)");
    for sec in 1..=90 {
        thread::sleep(Duration::from_secs(1));

        let tabs_snapshot = {
            let tabs_arc = browser.get_tabs();
            let guard = tabs_arc.lock().unwrap();
            guard.clone()
        };

        for tab in &tabs_snapshot {
            let url = tab.get_url();
            if url.contains("NetForms") || url.contains("ROAM") {
                last_url = url.clone();

                if let Ok(r) = tab.evaluate(
                    "document.body ? document.body.innerText.includes('Sorry, something went wrong') : false",
                    false,
                ) {
                    if r.value.and_then(|v| v.as_bool()).unwrap_or(false) {
                        roam_error_seen = true;
                        break;
                    }
                }

                if let Ok(r) = tab.evaluate("document.querySelector('#e360Frame') !== null", false) {
                    if r.value.and_then(|v| v.as_bool()).unwrap_or(false) {
                        auth_verified = true;
                        break;
                    }
                }
            }
        }

        if auth_verified || roam_error_seen {
            break;
        }

        if sec % 5 == 0 {
            let _ = app_handle.emit(
                "activation-debug",
                format!(
                    "Verifying authentication... {}s of 90s. Current URL: {}",
                    sec, last_url
                ),
            );
        }
    }

    cleanup_activation_browser(child_pid, &user_data_dir);

    if auth_verified {
        let marker_path = user_data_dir.join("activation_success.marker");
        let stamp = chrono::Local::now().to_rfc3339();
        let _ = std::fs::write(&marker_path, stamp);
        let _ = app_handle.emit(
            "activation-debug",
            "Activation succeeded. NTLM tokens are now cached for future submissions.",
        );
        Ok("ROAM connection activated successfully".to_string())
    } else if roam_error_seen {
        Err(format!("ROAM page loaded but returned 'Sorry, something went wrong'. Last URL: {}. The ROAM server may be down. Try again in a few minutes.", last_url))
    } else {
        Err(format!("Activation timed out after 90 seconds. The ROAM form never finished loading. Last URL seen: {}. Common causes: (1) SSO or MFA was not completed in the Edge window, (2) you are not on the corporate network or VPN, (3) the ROAM site is temporarily unavailable. Please retry.", last_url))
    }
}
/// One-shot warmup submission. Performs a single attempt to submit a
/// deliberately-broken observation (VFL Card Type = "ZZZZZ-test-not-real")
/// against ROAM. Returns Ok("warmed") if ROAM returns the validation error
/// dialog, which is the signal that the cookie/cache state is now warmed up
/// for real submissions.
///
/// The `visible` parameter controls whether Edge runs headless (false) or
/// with a visible window (true). For fresh installs where the user has no
/// cached ROAM cookies, headless mode hits the SSO redirect and stalls.
/// The frontend's orchestration first tries headless, detects the SSO
/// redirect via a specific error, then re-invokes this with visible=true so
/// the user can sign in. Once the user signs in once, the edge_profile
/// caches the cookies and all subsequent runs work headless again.
///
/// Specific error returns the frontend cares about:
///   - "sso_redirect_needs_visible" - headless detected SSO, fall back to visible
///   - "guard_tripped: ..." - real record may have been created, alert dev
///   - "warmed" - success, marker should be written
///
/// Retry logic lives in the frontend, not here. This function is one shot.
#[tauri::command]
async fn warmup_submission(visible: bool, app_handle: tauri::AppHandle) -> Result<String, String> {
    let _profile_guard = edge_profile_lock().lock().await;
    // Edge executable path
    let edge_path =
        std::path::PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe");
    let edge_exe = if edge_path.exists() {
        edge_path
    } else {
        std::path::PathBuf::from("msedge.exe")
    };

    // Shared edge_profile (same as ROAM submission, so SSO cookies are populated)
    let user_data_dir = app_handle
        .path()
        .app_data_dir()
        .map(|p| p.join("edge_profile"))
        .map_err(|e| format!("Failed to get app data dir: {}", e))?;
    let _ = std::fs::create_dir_all(&user_data_dir);

    // Clean up any zombie Edge using our profile (this call already waits for exit)
    kill_edge_by_profile(&user_data_dir);
    thread::sleep(Duration::from_millis(500));
    let _ = std::fs::remove_file(user_data_dir.join("SingletonLock"));
    let _ = std::fs::remove_file(user_data_dir.join("SingletonCookie"));
    let _ = std::fs::remove_file(user_data_dir.join("SingletonSocket"));

    // Clean up session state to prevent restore prompts
    let session_file = user_data_dir.join("Default").join("Preferences");
    if session_file.exists() {
        if let Ok(content) = std::fs::read_to_string(&session_file) {
            let cleaned = content.replace("\"exit_type\":\"Crashed\"", "\"exit_type\":\"Normal\"");
            let _ = std::fs::write(&session_file, cleaned);
        }
    }

    let devtools_file = user_data_dir.join("DevToolsActivePort");
    let _ = std::fs::remove_file(&devtools_file);

    // Launch Edge in headless mode pointing at ROAM
    let user_data_arg = format!("--user-data-dir={}", user_data_dir.display());
    let (roam_url_inner, roam_whitelist_inner) = get_roam_config(&app_handle);
    let mut cmd = std::process::Command::new(&edge_exe);
    cmd.arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-popup-blocking")
        .arg("--disable-extensions")
        .arg("--disable-session-crashed-bubble")
        .arg("--no-restore-state-check")
        .arg("--disable-features=InfiniteSessionRestore")
        .arg(format!("--auth-server-whitelist={}", roam_whitelist_inner))
        .arg(format!("--auth-negotiate-delegate-whitelist={}", roam_whitelist_inner))
        .arg(&user_data_arg)
        .arg("--remote-debugging-port=0");

    // Headless flags only when caller has not requested visible mode.
    // Visible mode is used as a fallback when SSO redirects are detected,
    // so the user can sign in to Hatch and populate the edge_profile cookies.
    if !visible {
        cmd.arg("--headless=new")
            .arg("--disable-gpu")
            .arg("--disable-software-rasterizer")
            .arg("--disable-dev-shm-usage");
    } else {
        for arg in small_window_args(SMALL_PAGE, SMALL_SCALE) {
            cmd.arg(arg);
        }
    }

    cmd.arg(&roam_url_inner);

    let edge_pid = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn Edge for warmup: {}", e))?
        .id();

    // Wait for DevTools port file
    let mut ws_url: Option<String> = None;
    for _ in 0..30 {
        if let Ok(content) = std::fs::read_to_string(&devtools_file) {
            let lines: Vec<&str> = content.lines().collect();
            if lines.len() >= 2 {
                ws_url = Some(format!("ws://127.0.0.1:{}{}", lines[0].trim(), lines[1].trim()));
                break;
            }
        }
        thread::sleep(Duration::from_secs(1));
    }
    let ws_url = match ws_url {
        Some(url) => url,
        None => {
            kill_process_tree(edge_pid);
            kill_edge_by_profile(&user_data_dir);
            return Err("Edge did not expose DevTools port for warmup within 30s".to_string());
        }
    };

    let browser = match Browser::connect(ws_url) {
        Ok(b) => b,
        Err(e) => {
            kill_process_tree(edge_pid);
            kill_edge_by_profile(&user_data_dir);
            return Err(format!("Warmup failed to connect to Edge DevTools: {}", e));
        }
    };
    thread::sleep(Duration::from_secs(1));

    // Acquire the ROAM tab
    let mut roam_tab = None;
    let mut fallback_tab = None;
    for _ in 0..15 {
        let tabs_snapshot = {
            let tabs_arc = browser.get_tabs();
            let guard = tabs_arc.lock().unwrap();
            guard.clone()
        };
        for t in &tabs_snapshot {
            let url = t.get_url();
            if url.contains("NetForms") || url.contains("ROAM") {
                roam_tab = Some(t.clone());
                break;
            }
            if !url.is_empty()
                && url != "about:blank"
                && !url.starts_with("chrome://")
                && !url.starts_with("edge://")
                && !url.starts_with("devtools://")
            {
                fallback_tab = Some(t.clone());
            }
        }
        if roam_tab.is_some() {
            break;
        }
        thread::sleep(Duration::from_secs(1));
    }
    let tab = match roam_tab.or(fallback_tab) {
        Some(t) => t,
        None => {
            kill_process_tree(edge_pid);
            kill_edge_by_profile(&user_data_dir);
            return Err("Warmup could not find a usable Edge tab".to_string());
        }
    };

    if visible {
        fit_page(&tab, SMALL_PAGE, SMALL_SCALE);
    }

    // Suppress JS error dialogs
    let _ = tab.evaluate(
        "window.onerror = function() { return true; };",
        false,
    );

    // Wait for the iframe to appear (up to 45s, like submit_observation;
    // longer while the user signs in in a visible window)
    let mut frame_found = false;
    let mut wait_secs = 45;
    let mut waited = 0;
    let mut warmup_watch = SignInWatch::default();
    while waited < wait_secs {
        waited += 1;
        if visible {
            let on_sign_in = is_sign_in_url(&tab.get_url());
            if on_sign_in {
                wait_secs = 240;
            }
            // Ask the user only once the page stays on sign-in (it often
            // completes by itself in a moment).
            sign_in_prompt(warmup_watch.held(on_sign_in) >= PROMPT_SIGN_IN_GRACE, "ROAM", Some(edge_pid));
        }
        let check = tab.evaluate("document.querySelector('#e360Frame') !== null", false);
        if let Ok(r) = check {
            if r.value.and_then(|v| v.as_bool()).unwrap_or(false) {
                frame_found = true;
                break;
            }
        }
        thread::sleep(Duration::from_secs(1));
    }
    sign_in_prompt(false, "ROAM", None);
    if !frame_found {
        kill_process_tree(edge_pid);
        kill_edge_by_profile(&user_data_dir);
        {
        let landed_url = tab.get_url();
        let sso_hosts = ["microsoftonline.com", "login.live.com", "login.microsoft.com", "/adfs/", "okta.com"];
        if !visible && sso_hosts.iter().any(|p| landed_url.contains(p)) {
            return Err("sso_redirect_needs_visible".to_string());
        }
        let landed_short = landed_url.split('?').next().unwrap_or("").to_string();
        return Err(format!("Warmup: ROAM iframe did not appear within 45s (page was: {})", landed_short));
    }
    }

    // Wait for form inputs to render
    let mut form_ready = false;
    for _ in 0..150 {
        let check = tab.evaluate(
            r#"
            (function() {
                const fc = document.querySelector('#e360Frame');
                if (!fc) return false;
                const frame = fc.contentWindow.document;
                const isBusy = frame.querySelector('.busy') !== null || frame.querySelector('.loading-overlay') !== null;
                const hasInputs = frame.querySelectorAll('input[type="text"]').length > 5;
                return !isBusy && hasInputs;
            })()
            "#,
            false,
        );
        if let Ok(r) = check {
            if r.value.and_then(|v| v.as_bool()).unwrap_or(false) {
                form_ready = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(200));
    }
    if !form_ready {
        kill_process_tree(edge_pid);
        kill_edge_by_profile(&user_data_dir);
        return Err("Warmup: form did not render within 30s".to_string());
    }

    // Inject TWO MutationObservers before submitting:
    //   1. WARMUP_SUCCESS: watches for the rejection signal we expect
    //   2. SAFETY_GUARD:   watches for the real success toast, which during
    //      warmup means our broken value was accidentally accepted
    let _ = tab.evaluate(
        r#"
        (function() {
            const fc = document.querySelector('#e360Frame');
            if (!fc) return;
            try {
                const frame = fc.contentWindow;
                frame.__warmupRejected = false;
                frame.__warmupGuardTripped = false;
                const obs = new MutationObserver(function(mutations) {
                    for (const m of mutations) {
                        const checkNode = (n) => {
                            if (!n || n.nodeType !== 1) return;
                            const text = n.textContent || '';
                            const id = n.id || '';
                            // Safety guard FIRST - this is the bad case
                            if (text.includes('Record was saved successfully') ||
                                text.includes('saved successfully')) {
                                frame.__warmupGuardTripped = true;
                            }
                            // Then the warmup success signal. ONLY the specific
                            // validation error text counts. The innerWindowContainer
                            // id was producing false positives because that element
                            // is part of the normal ROAM form structure, not a
                            // signal of validation rejection.
                            if (text.includes('Please correct the following issues') ||
                                text.includes('The value entered is not valid')) {
                                frame.__warmupRejected = true;
                            }
                        };
                        for (const n of m.addedNodes) checkNode(n);
                        if (m.target) checkNode(m.target);
                    }
                });
                obs.observe(frame.document.body, {
                    childList: true,
                    subtree: true,
                    characterData: true,
                    attributes: true
                });
            } catch(e) {}
        })()
        "#,
        false,
    );

    // Build the hardcoded warmup payload
    // Date: today minus exactly 1 month, same day-of-month and hour
    let now = chrono::Local::now();
    let warmup_date = now
        .checked_sub_months(chrono::Months::new(1))
        .unwrap_or(now);
    let formatted_date = warmup_date.format("%d/%b/%Y").to_string();
    let formatted_time = warmup_date.format("%H:%M").to_string();

    let payload = serde_json::json!({
        "project":      "Hatch Global (Project View)",
        "office":       "Johannesburg",
        "address":      "58 Emerald Parkway Road, Greenstone Hill",
        "exactLoc":     "Office stairwell",
        "date":         formatted_date,
        "time":         formatted_time,
        "isContractor": false,
        "isWorkHours":  true,
        "obsType":      "Condition",
        "obsSafe":      "Safe",
        "officeLoc":    "Hatch office",
        "details":      "Observed colleague holding onto the handrail when going up the stairs to ensure safety. Auto setup - do not record - first launch v0.4.9.",
        "action":       "Reminded the team to always hold onto the handrail when using the stairs. Auto setup - do not record - first launch v0.4.9.",
        "category":     "Fall from Above Slips/Trips/Falls",
        "cardType":     "ZZZZZ-test-not-real"
    });

    // The form-fill script. Same logic as submit_observation except:
    //  - VFL field receives the raw broken cardType value verbatim, no enum lookup
    //  - Logs are not persisted to disk
    let script = format!(
        r#"
        (async function() {{
            const data = {};
            const sleep = ms => new Promise(r => setTimeout(r, ms));
            const fc = document.querySelector('#e360Frame');
            if (!fc) return;
            const frame = fc.contentWindow.document;

            async function setField(index, value, waitTime = 0) {{
                if (!value) return;
                const inputs = Array.from(frame.querySelectorAll('input[type="text"], textarea, select'));
                const el = inputs[index];
                if (el) {{
                    el.focus();
                    el.click();
                    await sleep(50);
                    el.value = value;
                    el.dispatchEvent(new Event('input', {{ bubbles: true }}));
                    el.dispatchEvent(new Event('change', {{ bubbles: true }}));
                    if (waitTime > 0) await sleep(waitTime);
                    el.dispatchEvent(new KeyboardEvent('keydown', {{ bubbles: true, cancelable: true, key: 'Tab', code: 'Tab' }}));
                    await sleep(200);
                }}
            }}

            async function setIndexedRadio(startIndex, isYes) {{
                const radios = Array.from(frame.querySelectorAll('input[type="radio"]'));
                const target = radios[isYes ? startIndex : startIndex + 1];
                if (target) {{ target.click(); await sleep(50); }}
            }}

            await setField(2, data.project, 1000);
            await setField(10, data.office, 1000);
            await setField(13, data.office, 1000);
            await setField(25, data.officeLoc, 500);
            await setField(26, data.officeLoc, 1000);
            await setField(29, data.address, 1000);
            await setField(30, data.exactLoc, 0);
            await setField(33, data.date, 0);
            if (data.time) {{ await setField(34, data.time, 0); }}
            await setField(37, data.obsType, 1000);
            await setField(40, data.obsSafe, 500);
            await setField(41, data.details, 0);
            await setField(42, data.action, 0);
            await setField(45, data.category, 500);
            await setIndexedRadio(0, data.isContractor === true);
            await setIndexedRadio(2, data.isWorkHours === true);
            await sleep(100);
            // VFL field gets the BROKEN value directly
            await setField(49, data.cardType, 1000);
            await sleep(500);

            const buttons = Array.from(frame.querySelectorAll('button, input[type="button"], input[type="submit"], [role="button"]'));
            if (buttons[2]) {{
                buttons[2].focus();
                buttons[2].click();
                await sleep(2500);
            }}
        }})();
        "#,
        payload
    );

    // Before running the form-fill, check if we hit an SSO redirect.
    // The fastest path to "headless can't authenticate" detection is to
    // check the current URL. If it points to a Microsoft sign-in or ADFS
    // domain, we know the form will never load and we should bail early
    // so the frontend can re-invoke with visible mode.
    //
    // Only do this check when running headless. In visible mode we WANT
    // the user to sign in, so a redirect URL is expected and normal.
    if !visible {
        let url_check = tab.evaluate("location.href", true);
        if let Ok(r) = url_check {
            if let Some(url) = r.value.as_ref().and_then(|v| v.as_str()) {
                eprintln!("[warmup] Current page URL: {}", url);
                let sso_patterns = [
                    "microsoftonline.com",
                    "login.live.com",
                    "login.microsoft.com",
                    "/adfs/",
                    "okta.com",
                ];
                for pattern in &sso_patterns {
                    if url.contains(pattern) {
                        eprintln!("[warmup] SSO redirect detected (matched '{}') - bailing for visible fallback", pattern);
                        kill_process_tree(edge_pid);
                        kill_edge_by_profile(&user_data_dir);
                        return Err("sso_redirect_needs_visible".to_string());
                    }
                }
            }
        }
    }

    eprintln!("[warmup] About to evaluate form-fill script");
    match tab.evaluate(&script, false) {
        Ok(_) => eprintln!("[warmup] Form-fill script evaluated OK"),
        Err(e) => eprintln!("[warmup] Form-fill script evaluate ERROR: {}", e),
    }

    // Poll for the warmup result (up to 60 seconds, 500ms per iteration).
    let mut result: Option<Result<String, String>> = None;
    let mut last_state = (false, false);
    for tick in 0..120 {
        thread::sleep(Duration::from_millis(500));
        // Combined check: poll the iframe DOM directly for the validation error
        // text AND the MutationObserver flags. The DOM scan is the workhorse
        // because the observer can be detached when the page re-renders.
        //
        // Headless_chrome v1.0's tab.evaluate() does NOT serialize object return
        // values by default - the return comes back as a remote object handle
        // we cannot easily destructure in Rust. So we return a JSON STRING
        // instead and parse it ourselves. This is the reliable cross-version path.
        //
        // CRITICAL: We must only trigger on the SPECIFIC text "Please correct the
        // following issues" that appears after a failed submit. We previously
        // used innerWindowContainer as a fallback signal, but that DOM element is
        // present in the normal ROAM form even before any submit - causing a
        // false-positive rejection on poll #0. The marker would get written
        // immediately without the form ever being filled or submitted.
        let direct_check = tab.evaluate(
            r#"
            (function() {
                const fc = document.querySelector('#e360Frame');
                if (!fc) return JSON.stringify({ rejected: false, guard: false, mode: 'no_frame', bodyLen: 0 });
                try {
                    const frame = fc.contentWindow;
                    const doc = frame.document;
                    const bodyText = (doc.body && doc.body.textContent) || '';
                    const observerRejected = frame.__warmupRejected === true;
                    const observerGuard = frame.__warmupGuardTripped === true;
                    // ONLY the specific validation error text counts as rejection.
                    // The innerWindowContainer selector was producing false positives.
                    const directRejected =
                        bodyText.indexOf('Please correct the following issues') !== -1 ||
                        bodyText.indexOf('The value entered is not valid') !== -1;
                    const directGuard =
                        bodyText.indexOf('Record was saved successfully') !== -1 ||
                        bodyText.indexOf('saved successfully') !== -1;
                    return JSON.stringify({
                        rejected: observerRejected || directRejected,
                        guard: observerGuard || directGuard,
                        mode: directRejected ? 'direct' : (observerRejected ? 'observer' : 'none'),
                        bodyLen: bodyText.length
                    });
                } catch(e) {
                    return JSON.stringify({ rejected: false, guard: false, mode: 'eval_error: ' + e.message, bodyLen: -1 });
                }
            })()
            "#,
            false,
        );

        // ALWAYS log every 10 ticks (5 seconds) regardless of outcome,
        // including on tab.evaluate errors. The silent-on-error path was
        // hiding the actual reason warmup was failing.
        let should_log = tick % 10 == 0;

        match direct_check {
            Ok(r) => {
                // The JS returns a JSON string. Extract the string, parse it.
                let json_str = r.value.as_ref().and_then(|v| v.as_str()).map(|s| s.to_string());
                match json_str {
                    Some(s) => {
                        match serde_json::from_str::<serde_json::Value>(&s) {
                            Ok(parsed) => {
                                let obj = parsed.as_object();
                                let guard_tripped = obj.and_then(|o| o.get("guard")).and_then(|v| v.as_bool()).unwrap_or(false);
                                let rejected = obj.and_then(|o| o.get("rejected")).and_then(|v| v.as_bool()).unwrap_or(false);
                                let mode = obj.and_then(|o| o.get("mode")).and_then(|v| v.as_str()).unwrap_or("?").to_string();
                                let body_len = obj.and_then(|o| o.get("bodyLen")).and_then(|v| v.as_i64()).unwrap_or(0);
                    if should_log || (guard_tripped, rejected) != last_state {
                        eprintln!("[warmup] poll #{}: guard={}, rejected={}, mode={}, bodyLen={}",
                            tick, guard_tripped, rejected, mode, body_len);
                        last_state = (guard_tripped, rejected);
                        // If body is suspiciously small, dump its contents so we can see
                        // what's actually in the page during a false-positive rejection.
                        if rejected && body_len > 0 && body_len < 8000 {
                            let dump = tab.evaluate(
                                r#"
                                (function() {
                                    const fc = document.querySelector('#e360Frame');
                                    if (!fc) return JSON.stringify({ src: 'no_frame', text: '' });
                                    try {
                                        const frame = fc.contentWindow.document;
                                        return JSON.stringify({
                                            src: 'iframe',
                                            url: fc.contentWindow.location.href,
                                            title: frame.title,
                                            text: (frame.body.textContent || '').slice(0, 3000)
                                        });
                                    } catch(e) { return JSON.stringify({ src: 'error', text: e.message }); }
                                })()
                                "#,
                                false,
                            );
                            if let Ok(d) = dump {
                                if let Some(s) = d.value.as_ref().and_then(|v| v.as_str()) {
                                    eprintln!("[warmup] SMALL-BODY DUMP: {}", s);
                                }
                            }
                        }
                    }
                                if guard_tripped {
                                    result = Some(Err("guard_tripped: warmup submission was accidentally accepted by ROAM. A real record may have been created. Check ROAM dashboard.".to_string()));
                                    break;
                                }
                                // Only accept rejection signals after poll #5 (~2.5 seconds in)
                                // to give the form-fill script time to actually submit. This
                                // protects against any future false-positive on initial page load.
                                if rejected && tick >= 5 {
                                    result = Some(Ok("warmed".to_string()));
                                    break;
                                }
                                if rejected && tick < 5 {
                                    eprintln!("[warmup] poll #{}: rejected=true seen too early, ignoring (waiting for tick >= 5)", tick);
                                }
                            }
                            Err(e) => {
                                if should_log {
                                    eprintln!("[warmup] poll #{}: JSON parse error: {} (raw: {})", tick, e, s.chars().take(100).collect::<String>());
                                }
                            }
                        }
                    }
                    None => {
                        if should_log {
                            let value_debug = r.value.as_ref().map(|v| format!("{:?}", v).chars().take(80).collect::<String>()).unwrap_or_else(|| "None".to_string());
                            eprintln!("[warmup] poll #{}: value is not a string (got: {})", tick, value_debug);
                        }
                    }
                }
            }
            Err(e) => {
                if should_log {
                    eprintln!("[warmup] poll #{}: tab.evaluate Err: {}", tick, e);
                }
            }
        }
    }

    // Always close Edge regardless of outcome
    kill_process_tree(edge_pid);
    kill_edge_by_profile(&user_data_dir);

    match result {
        Some(Ok(s)) => Ok(s),
        Some(Err(e)) => Err(e),
        None => Err("Warmup timed out after 60s waiting for ROAM validation response".to_string()),
    }
}

/// The app, for telling it about sign-in windows from anywhere.
static APP_HANDLE: std::sync::OnceLock<tauri::AppHandle> = std::sync::OnceLock::new();

/// Set while a submission waits for the shared Edge profile, so long
/// background reads (the employee directory) stop and let it go first.
pub(crate) static EDGE_WANTED: AtomicBool = AtomicBool::new(false);
static SIGN_IN_WAITING: AtomicBool = AtomicBool::new(false);

/// Tells the app whether a visible Edge window is waiting for the user to
/// sign in to Microsoft (`what` says what for), so it can ask them to look
/// for it; brings that window to the front. Only for sign-in pages, not
/// other visible windows. Repeated calls with the same state do nothing.
pub(crate) fn sign_in_prompt(waiting: bool, what: &str, edge_pid: Option<u32>) {
    if SIGN_IN_WAITING.swap(waiting, Ordering::SeqCst) == waiting {
        return;
    }
    if let Some(app) = APP_HANDLE.get() {
        let _ = app.emit("sign-in-prompt", serde_json::json!({ "waiting": waiting, "what": what }));
    }
    if let (true, Some(pid)) = (waiting, edge_pid) {
        let ps = format!(
            "Add-Type -AssemblyName Microsoft.VisualBasic; for ($i = 0; $i -lt 5; $i++) {{ try {{ [Microsoft.VisualBasic.Interaction]::AppActivate({}); break }} catch {{ Start-Sleep -Milliseconds 500 }} }}",
            pid
        );
        let _ = std::process::Command::new("powershell").args(["-NoProfile", "-NonInteractive", "-Command", &ps]).creation_flags(0x08000000).spawn();
    }
}

fn remember_screen_size(app_handle: &tauri::AppHandle) {
    if let Some(m) = app_handle.primary_monitor().ok().flatten() {
        let scale = m.scale_factor().max(1.0);
        set_screen_size(((m.size().width as f64 / scale) as i32, (m.size().height as f64 / scale) as i32));
    }
}

/// In a small window, lays the page out as on a normal-size screen and
/// shrinks it to fit, so sites look and behave as in a full window.
pub(crate) fn fit_page(tab: &headless_chrome::Tab, page: (u32, u32), scale: f64) {
    let _ = tab.call_method(headless_chrome::protocol::cdp::Emulation::SetDeviceMetricsOverride {
        width: page.0,
        height: page.1,
        device_scale_factor: 0.0,
        mobile: false,
        scale: Some(scale),
        screen_width: None,
        screen_height: None,
        position_x: None,
        position_y: None,
        dont_set_visible_size: None,
        screen_orientation: None,
        viewport: None,
        display_feature: None,
        device_posture: None,
    });
}

/// Submits an observation, recording the attempt in the submissions log
/// (see submission_log.rs) whatever the outcome.
#[tauri::command]
async fn submit_observation(
    payload: String,
    headless: bool,
    popup: Option<bool>,
    state: State<'_, CancellationState>,
    app_handle: tauri::AppHandle,
) -> Result<String, String> {
    let mode = if popup.unwrap_or(false) {
        "Small visible window (automatic retry)"
    } else if headless {
        "Hidden"
    } else {
        "Visible (debug mode)"
    };
    submission_log::begin();
    let result = submit_observation_run(payload.clone(), headless, popup, state, app_handle.clone()).await;
    sign_in_prompt(false, "ROAM", None);
    submission_log::finish(&app_handle, &payload, mode, &result);
    result
}

async fn submit_observation_run(
    payload: String,
    headless: bool,
    popup: Option<bool>,
    state: State<'_, CancellationState>,
    app_handle: tauri::AppHandle,
) -> Result<String, String> {
    // `popup`: a visible run the app started by itself after a hidden run
    // failed. It uses a small window in the corner of the screen instead of
    // a full-size one, and closes when done like a hidden run.
    let popup = popup.unwrap_or(false);
    state.0.store(false, Ordering::SeqCst);
    EDGE_WANTED.store(true, Ordering::SeqCst);
    let _profile_guard = edge_profile_lock().lock().await;
    EDGE_WANTED.store(false, Ordering::SeqCst);
    let json_payload: serde_json::Value =
        serde_json::from_str(&payload).map_err(|e| format!("Failed to parse payload: {}", e))?;

    // Determine Edge executable path
    let edge_path =
        std::path::PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe");
    let edge_exe = if edge_path.exists() {
        edge_path
    } else {
        std::path::PathBuf::from("msedge.exe")
    };

    // Retry loop: up to 3 attempts to launch browser and navigate to ROAM
    let max_nav_attempts = 3;
    let mut last_nav_error = String::from("Unknown error");
    let mut nav_browser: Option<Browser> = None;
    let mut nav_tab = None;
    let mut nav_hidden = headless;
    let mut nav_pid: Option<u32> = None;

    // Use shared edge_profile (same as activation, so NTLM tokens are available)
    let user_data_dir = app_handle
        .path()
        .app_data_dir()
        .map(|p| p.join("edge_profile"))
        .map_err(|e| format!("Failed to get app data dir: {}", e))?;
    let _ = std::fs::create_dir_all(&user_data_dir);

    for attempt in 1..=max_nav_attempts {
        if state.0.load(Ordering::SeqCst) {
            return Err("Submission cancelled".to_string());
        }

        let _ = app_handle.emit(
            "submission-progress",
            format!("Phase 1/5: Launching Edge browser (attempt {}/{})...", attempt, max_nav_attempts),
        );

        // Kill Edge processes using our profile that may hold the lock
        kill_edge_by_profile(&user_data_dir);
        thread::sleep(Duration::from_secs(2));

        // Remove Singleton lock files that block new Edge launches. These are
        // left behind by ungraceful Edge exits and are the #1 reason headless
        // mode silently fails to expose a DevTools port even though the Edge
        // process spawned.
        let _ = std::fs::remove_file(user_data_dir.join("SingletonLock"));
        let _ = std::fs::remove_file(user_data_dir.join("SingletonCookie"));
        let _ = std::fs::remove_file(user_data_dir.join("SingletonSocket"));

        // Start clean: no restored tabs from the previous run, no restore prompt.
        clear_edge_session_restore(&user_data_dir);

        // Delete old DevToolsActivePort so we detect the fresh one
        let devtools_file = user_data_dir.join("DevToolsActivePort");
        let _ = std::fs::remove_file(&devtools_file);

        // Spawn Edge with remote debugging (port=0 picks a random free port)
        let user_data_arg = format!("--user-data-dir={}", user_data_dir.display());
        let mut cmd = std::process::Command::new(&edge_exe);
        let (roam_url_inner, roam_whitelist_inner) = get_roam_config(&app_handle);
        cmd.arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-popup-blocking")
            .arg("--disable-extensions")
            .arg("--disable-session-crashed-bubble")
            .arg("--no-restore-state-check")
            .arg("--disable-features=InfiniteSessionRestore")
            .arg(format!("--auth-server-whitelist={}", roam_whitelist_inner))
            .arg(format!("--auth-negotiate-delegate-whitelist={}", roam_whitelist_inner))
            .arg(&user_data_arg)
            .arg("--remote-debugging-port=0");

        // On the final attempt, fall back to visible mode if headless was
        // requested. Headless Edge with a --user-data-dir that was previously
        // used by a visible session (e.g. our activation flow) can fail to
        // expose a DevTools port even though Edge launches. Visible mode is
        // the reliable fallback - the user briefly sees an Edge window pop up,
        // get filled, and close, but the submission completes.
        let use_headless = headless && attempt < max_nav_attempts;
        // A visible window the user did not ask for (popup retry, or the
        // last-attempt fallback above) is kept small and out of the way.
        let small_window = !use_headless && (popup || headless);
        if small_window {
            for arg in small_window_args(SMALL_PAGE, SMALL_SCALE) {
                cmd.arg(arg);
            }
        }
        if use_headless {
            cmd.arg("--headless=new")
                .arg("--disable-gpu")
                .arg("--disable-software-rasterizer")
                .arg("--disable-dev-shm-usage");
        } else if headless && attempt == max_nav_attempts {
            let _ = app_handle.emit(
                "submission-progress",
                "Phase 1/5: Headless mode failed - retrying with a visible Edge window...",
            );
        }

        // Pass the ROAM URL as a positional argument so Edge navigates to it
        // at startup. This is the same approach activate_handshake uses, which
        // works reliably every time. Using headless_chrome's new_tab() and
        // tab.navigate_to() against corporate-managed Edge is what was hanging
        // the submission flow indefinitely.
        cmd.arg(&roam_url_inner);

        let edge_pid = match cmd.spawn() {
            Ok(child) => child.id(),
            Err(e) => {
                last_nav_error = format!(
                    "Attempt {}/{}: Failed to spawn Edge: {}",
                    attempt, max_nav_attempts, e
                );
                thread::sleep(Duration::from_secs(2));
                continue;
            }
        };

        // Wait for DevToolsActivePort file (Edge writes port + WS path here)
        let mut ws_url: Option<String> = None;
        for _ in 0..30 {
            if state.0.load(Ordering::SeqCst) {
                kill_edge_by_profile(&user_data_dir);
                return Err("Submission cancelled".to_string());
            }
            if let Ok(content) = std::fs::read_to_string(&devtools_file) {
                let lines: Vec<&str> = content.lines().collect();
                if lines.len() >= 2 {
                    let port = lines[0].trim();
                    let path = lines[1].trim();
                    ws_url = Some(format!("ws://127.0.0.1:{}{}", port, path));
                    break;
                }
            }
            thread::sleep(Duration::from_secs(1));
        }

        let ws_url = match ws_url {
            Some(url) => url,
            None => {
                last_nav_error = format!(
                    "Attempt {}/{}: DevTools connection not available after 30s",
                    attempt, max_nav_attempts
                );
                kill_edge_by_profile(&user_data_dir);
                thread::sleep(Duration::from_secs(2));
                continue;
            }
        };

        // Connect to Edge via DevTools WebSocket
        let browser = match Browser::connect(ws_url) {
            Ok(b) => b,
            Err(e) => {
            last_nav_error = format!(
                "Attempt {}/{}: Failed to connect to Edge DevTools: {}",
                attempt, max_nav_attempts, e
            );
            kill_edge_by_profile(&user_data_dir);
                thread::sleep(Duration::from_secs(2));
                continue;
            }
        };

        thread::sleep(Duration::from_secs(1));

        // Grab a usable tab without doing URL pattern matching. Edge was
        // launched with the ROAM URL as a positional arg, so a tab is already
        // navigating to it - but corporate SSO/ADFS can redirect the tab
        // through other hostnames during the NTLM challenge, which makes URL
        // pattern matching unreliable.
        //
        // Strategy: prefer a tab whose URL clearly matches ROAM, but otherwise
        // fall back to any non-blank, non-chrome:// tab. The Phase 3 iframe
        // poll below is the real readiness check - it verifies the actual
        // ROAM form DOM element exists, which is a structurally tighter
        // signal than any URL match could be.
        let mut roam_tab = None;
        let mut fallback_tab = None;
        for _ in 0..15 {
            if state.0.load(Ordering::SeqCst) {
                kill_edge_by_profile(&user_data_dir);
                return Err("Submission cancelled".to_string());
            }
            let tabs_snapshot = {
                let tabs_arc = browser.get_tabs();
                let guard = tabs_arc.lock().unwrap();
                guard.clone()
            };
            for t in &tabs_snapshot {
                let url = t.get_url();
                if url.contains("NetForms") || url.contains("ROAM") {
                    roam_tab = Some(t.clone());
                    break;
                }
                if !url.is_empty()
                    && url != "about:blank"
                    && !url.starts_with("chrome://")
                    && !url.starts_with("edge://")
                    && !url.starts_with("devtools://")
                {
                    fallback_tab = Some(t.clone());
                }
            }
            if roam_tab.is_some() {
                break;
            }
            thread::sleep(Duration::from_secs(1));
        }

        let tab = match roam_tab.or(fallback_tab) {
            Some(t) => t,
            None => {
                last_nav_error = format!(
                    "Attempt {}/{}: Edge launched but no usable tab appeared within 15 seconds (Edge may have crashed)",
                    attempt, max_nav_attempts
                );
                kill_edge_by_profile(&user_data_dir);
                thread::sleep(Duration::from_secs(2));
                continue;
            }
        };

        // When debugging (not headless), bring the Edge window to the foreground.
        // Tauri's windows_subsystem="windows" causes child windows to spawn behind
        // the app. AppActivate uses the Windows API to force-focus by PID.
        if !use_headless {
            let ps_focus = format!(
                "Add-Type -AssemblyName Microsoft.VisualBasic; for ($i = 0; $i -lt 5; $i++) {{ try {{ [Microsoft.VisualBasic.Interaction]::AppActivate({}); break }} catch {{ Start-Sleep -Milliseconds 500 }} }}",
                edge_pid
            );
            let _ = std::process::Command::new("powershell")
                .args(&["-NoProfile", "-NonInteractive", "-Command", &ps_focus])
                .creation_flags(0x08000000)
                .output();
        }

        // In the small window, lay the page out as on a normal-size screen and
        // shrink it to fit, so ROAM's form looks and behaves the same.
        if small_window {
            fit_page(&tab, SMALL_PAGE, SMALL_SCALE);
        }

        // Suppress common ROAM site JavaScript errors that trigger alert dialogs.
        // This is best-effort - if the page is mid-redirect (SSO/ADFS), evaluate
        // may fail. We don't care; the iframe-wait phase below handles all the
        // post-load checking.
        let _ = tab.evaluate(
            r#"
            window.onerror = function(message, url, line, col, error) {
                console.warn('Caught JS Error:', message, 'at', url, ':', line);
                return true;
            };
            "#,
            false,
        );

        // Trust the polling loop above - it already proved a tab was navigating
        // to ROAM. We deliberately do NOT re-check the URL here because corporate
        // SSO can briefly redirect the tab through an ADFS hostname during the
        // NTLM challenge, which would cause a false-negative on the URL pattern
        // match and trigger an unnecessary retry. The iframe-wait phase below
        // is the real readiness check.
        let _ = app_handle.emit(
            "submission-progress",
            format!("Phase 1/5: Tab acquired ({}). Continuing...", tab.get_url()),
        );
        // Only the one ROAM tab: close anything else Edge opened (for
        // example a tab restored from the previous run).
        {
            let others: Vec<_> = {
                let tabs_arc = browser.get_tabs();
                let guard = tabs_arc.lock().unwrap();
                guard.iter().filter(|t| t.get_target_id() != tab.get_target_id()).cloned().collect()
            };
            if !others.is_empty() {
                submission_log::note(&format!("Closed {} extra tab(s) Edge had opened", others.len()));
            }
            for t in others {
                let _ = t.close(false);
            }
        }
        nav_browser = Some(browser);
        nav_tab = Some(tab);
        nav_hidden = use_headless;
        nav_pid = Some(edge_pid);
        break;
    }

    let browser = nav_browser.ok_or_else(|| format!(
        "Could not reach the ROAM website after {} attempts (including a visible-mode fallback).\n\nLast error: {}\n\nMost likely causes:\n  1) Your NTLM tokens have expired - click the 'Connect' button again to re-authenticate.\n  2) You are not connected to the corporate network or VPN.\n  3) The ROAM server is temporarily down.\n  4) A stale Edge process is still holding the profile lock - close all Edge windows and retry.",
        max_nav_attempts, last_nav_error
    ))?;
    let tab = nav_tab.ok_or_else(|| format!(
        "Could not reach the ROAM website after {} attempts. Last error: {}",
        max_nav_attempts, last_nav_error
    ))?;

    let _ = app_handle.emit(
        "submission-progress",
        "Phase 2/5: Connected to ROAM. Waiting for the form page to load...",
    );

    // Polling for the iframe as per simple_roam_populator logic. A sign-in
    // page in a hidden window cannot be completed, so stop straight away and
    // let the app retry in a small visible window. In a visible window, give
    // the user time to sign in.
    let mut frame_found = false;
    let mut wait_secs = 45;
    let mut waited = 0;
    let mut submit_watch = SignInWatch::default();
    // After a (slow) sign-in, SAP's single sign-on often lands on the
    // launchpad's main page instead of ROAM: the redirect drops the part of
    // the address after '#' that opens ROAM. When the page has settled
    // somewhere without the form, send it back to the ROAM form address.
    let (form_url, _) = get_roam_config(&app_handle);
    // The view inside NetForms that is the ROAM form, e.g. "#/new/ROAM-Online".
    let target_hash = form_url.find('#').map(|i| form_url[i..].to_string()).unwrap_or_default();
    let mut settled_off_form = 0u32;
    let mut was_signing_in = false;
    let mut redirects = 0u32;
    // Once ROAM's view has shown, the app never changes the address again
    // (NetForms would ask to discard the form being filled).
    let mut reached_form_view = false;
    while waited < wait_secs {
        waited += 1;
        if state.0.load(Ordering::SeqCst) {
            return Err("Submission cancelled".to_string());
        }
        let on_sign_in = is_sign_in_url(&tab.get_url());
        let held = submit_watch.held(on_sign_in);
        if on_sign_in {
            // Microsoft often shows its sign-in page for a moment and then
            // signs in by itself: only a page that stays there needs the user.
            if nav_hidden {
                if held >= HIDDEN_SIGN_IN_GRACE {
                    drop(browser);
                    kill_edge_by_profile(&user_data_dir);
                    return Err("Sign-in needed: ROAM asked to sign in, which can't be done in the background.".to_string());
                }
            } else if held >= PROMPT_SIGN_IN_GRACE {
                if wait_secs < 240 {
                    wait_secs = 240;
                    let _ = app_handle.emit("submission-progress", "Sign in to Microsoft in the Edge window to continue...");
                }
                sign_in_prompt(true, "ROAM", nav_pid);
            }
            was_signing_in = true;
            settled_off_form = 0;
            thread::sleep(Duration::from_secs(1));
            continue;
        }
        sign_in_prompt(false, "ROAM", None);
        // Check for ROAM error message
        let error_check = tab
            .evaluate("document.body.innerText.includes('Sorry, something went wrong')", false)
            .map_err(|e| e.to_string())?;
        
        if error_check.value.and_then(|v| v.as_bool()).unwrap_or(false) {
            return Err("ROAM Server is offline. Please try again later.".to_string());
        }

        // The form is ready only on ROAM's own view (e.g. #/new/ROAM-Online):
        // NetForms' main page (#/main) is the same page with the same frame.
        let probe = tab
            .evaluate(
                &format!(
                    "(() => {{ const n = h => {{ try {{ h = decodeURIComponent(h); }} catch (e) {{}} return h.toLowerCase().replace(/[?].*$/, '').replace(/\\/+$/, ''); }}; const t = n({}); const here = n(location.hash); const last = t.split('/').pop(); return JSON.stringify({{ frame: !!document.querySelector('#e360Frame'), hash: location.hash, loaded: document.readyState === 'complete', onTarget: t === '' || here.startsWith(t) || (last.length > 3 && here.includes(last)) }}); }})()",
                    serde_json::to_string(&target_hash).unwrap_or_default()
                ),
                false,
            )
            .map_err(|e| e.to_string())?
            .value
            .and_then(|v| v.as_str().and_then(|t| serde_json::from_str::<serde_json::Value>(t).ok()))
            .unwrap_or_default();
        let on_target = probe["onTarget"].as_bool().unwrap_or(false);
        if on_target {
            reached_form_view = true;
        }
        if probe["frame"].as_bool().unwrap_or(false) && on_target {
            frame_found = true;
            break;
        }
        // On another view (most often #/main after a sign-in): switch to
        // ROAM's view by changing only the part after '#'. That keeps the
        // page and its sign-in; loading the address again would sign in
        // again and land on main once more.
        settled_off_form = if probe["loaded"].as_bool().unwrap_or(false) { settled_off_form + 1 } else { 0 };
        let patience = if was_signing_in { 2 } else { 3 };
        if !on_target && !reached_form_view && settled_off_form >= patience && redirects < 5 {
            redirects += 1;
            settled_off_form = 0;
            was_signing_in = false;
            submission_log::note(&format!(
                "On {} instead of the ROAM form - switching the view to {} (try {}/5)",
                tab.get_url(),
                target_hash,
                redirects
            ));
            let _ = app_handle.emit("submission-progress", "Phase 2/5: Signed in. Opening the ROAM form...");
            let js = format!(
                "(() => {{ const h = {}; if (location.hash.toLowerCase() !== h.toLowerCase()) {{ location.hash = h; }} return location.hash; }})()",
                serde_json::to_string(&target_hash).unwrap_or_default()
            );
            let _ = tab.evaluate(&js, false);
            wait_secs = wait_secs.max(waited + 30);
        }
        thread::sleep(Duration::from_secs(1));
    }

    if !frame_found {
        let final_url = tab.get_url();
        return Err(format!(
            "The ROAM form (#e360Frame iframe) never appeared, also after switching to the ROAM form view.\n\nThe browser ended up on: {}\n\nMost likely causes:\n  1) Your auth was rejected - click 'Connect' to re-authenticate.\n  2) Edge got stuck on an SSO/ADFS prompt that needed manual input - try submitting in visible mode (toggle the debug menu with Ctrl+Shift+Alt+D).\n  3) The ROAM backend is slow or partially down.",
            final_url
        ));
    }

    let _ = app_handle.emit(
        "submission-progress",
        "Phase 3/5: ROAM iframe detected. Waiting for input fields to render...",
    );

    // Wait for the form page to fully load by checking for the 'busy' overlay and ensuring inputs are present
    let mut form_ready = false;
    for _ in 0..150 {
        if state.0.load(Ordering::SeqCst) {
            return Err("Submission cancelled".to_string());
        }
        
        let check_ready = tab.evaluate(r#"
            (function() {
                const frameContainer = document.querySelector('#e360Frame');
                if (!frameContainer) return false;
                const frame = frameContainer.contentWindow.document;
                
                // Check if the "Busy" indicator is hidden/gone and at least one specific input exists
                const isBusy = frame.querySelector('.busy') !== null || frame.querySelector('.loading-overlay') !== null;
                const hasInputs = frame.querySelectorAll('input[type="text"]').length > 5;
                
                return !isBusy && hasInputs;
            })()
        "#, false).map_err(|e| e.to_string())?;

        if check_ready.value.and_then(|v| v.as_bool()).unwrap_or(false) {
            form_ready = true;
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }

    if !form_ready {
        return Err("Timed out after 30 seconds waiting for the ROAM form to finish rendering its input fields. The page loaded but the form is stuck on a 'busy' overlay. Try again, and if it keeps happening re-run Activate to refresh your auth.".to_string());
    }

    let _ = app_handle.emit(
        "submission-progress",
        "Phase 4/5: Filling form fields...",
    );

    // Inject a MutationObserver into the ROAM iframe BEFORE submitting.
    // This watches for the success toast and sets a persistent flag.
    // Even if the toast appears for only a fraction of a second, the observer catches it.
    let _ = tab.evaluate(r#"
        (function() {
            const frameContainer = document.querySelector('#e360Frame');
            if (!frameContainer) return;
            try {
                const frame = frameContainer.contentWindow;
                frame.__roamSubmitSuccess = false;
                const observer = new MutationObserver(function(mutations) {
                    for (const mutation of mutations) {
                        for (const node of mutation.addedNodes) {
                            if (node.nodeType === 1) {
                                const text = node.textContent || '';
                                if (text.includes('Record was saved successfully') ||
                                    text.includes('saved successfully')) {
                                    frame.__roamSubmitSuccess = true;
                                    observer.disconnect();
                                    return;
                                }
                            }
                        }
                        // Also check characterData changes and attribute changes
                        if (mutation.target && mutation.target.textContent) {
                            const text = mutation.target.textContent;
                            if (text.includes('Record was saved successfully') ||
                                text.includes('saved successfully')) {
                                frame.__roamSubmitSuccess = true;
                                observer.disconnect();
                                return;
                            }
                        }
                    }
                });
                observer.observe(frame.document.body, {
                    childList: true,
                    subtree: true,
                    characterData: true,
                    attributes: true
                });
            } catch(e) {}
        })()
    "#, false);

    // The script reports back through window.__roamFill (finished, its log,
    // any error) and window.__roamClicked (set just before Submit is
    // clicked), so the app waits for the form to be filled before it starts
    // waiting for ROAM's confirmation, and knows whether anything was
    // submitted if it fails.
    let script = format!(
        r#"
        window.__roamFill = null;
        window.__roamClicked = false;
        (async function() {{
            const data = {};
            const logs = [];
            const log = (msg) => logs.push(`[${{new Date().toISOString()}}] ${{msg}}`);
            const sleep = ms => new Promise(r => setTimeout(r, ms));
            
            log("Starting automation script");
            const frameContainer = document.querySelector('#e360Frame');
            if (!frameContainer) {{
                log("Error: Frame #e360Frame not found");
                return logs;
            }}
            const frame = frameContainer.contentWindow.document;

            async function setField(index, value, waitTime = 0, fieldName = "Field") {{
                if (!value) return;
                const inputs = Array.from(frame.querySelectorAll('input[type="text"], textarea, select'));
                const el = inputs[index];
                if (el) {{
                    log(`Filling ${{fieldName}} (index ${{index}}) with: ${{value}}`);
                    el.focus();
                    el.click();
                    await sleep(50);
                    el.value = value;
                    el.dispatchEvent(new Event('input', {{ bubbles: true }}));
                    el.dispatchEvent(new Event('change', {{ bubbles: true }}));
                    if (waitTime > 0) await sleep(waitTime);
                    el.dispatchEvent(new KeyboardEvent('keydown', {{ bubbles: true, cancelable: true, key: 'Tab', code: 'Tab' }}));
                    await sleep(200);
                }} else {{
                    log(`Warning: ${{fieldName}} (index ${{index}}) not found`);
                }}
            }}

            async function setIndexedRadio(startIndex, isYes, fieldName = "Radio") {{
                const radios = Array.from(frame.querySelectorAll('input[type="radio"]'));
                const targetIndex = isYes ? startIndex : startIndex + 1;
                const target = radios[targetIndex];
                if (target) {{
                    log(`Clicking ${{fieldName}} - ${{isYes ? "Yes" : "No"}} (index ${{targetIndex}})`);
                    target.click();
                    await sleep(50);
                }} else {{
                    log(`Warning: ${{fieldName}} (index ${{targetIndex}}) not found`);
                }}
            }}

            await setField(2, data.project, 1000, "Field 3");
            await setField(10, data.office, 1000, "Field 11");
            await setField(13, data.office, 1000, "Field 14");
            await setField(25, data.officeLoc, 500, "Office Loc (Field 26)");
            await setField(26, data.officeLoc, 1000, "Field 27");
            await setField(29, data.address, 1000, "Office Address (Field 30)");
            await setField(30, data.exactLoc, 0, "Exact Location (Field 31)");
            await setField(33, data.date, 0, "Date (Field 34)");

            if (data.time) {{
                const cleanTime = data.time.replace(/\s?[AP]M/i, '').trim();
                await setField(34, cleanTime, 0, "Time (Field 35)");
            }}

            await setField(37, data.obsType, 1000, "Observation Type (Field 38)");
            await setField(40, data.obsSafe, 500, "Status Safe/At Risk (Field 41)");
            await setField(41, data.details, 0, "Details (Field 42)");
            await setField(42, data.action, 0, "Action (Field 43)");
            await setField(45, data.category, 500, "Category (Field 46)");

            const contractorVal = data.isContractor === true || data.isContractor === "Yes";
            await setIndexedRadio(0, contractorVal, "Contractor");

            const workHoursVal = data.isWorkHours === true || data.isWorkHours === "Yes";
            await setIndexedRadio(2, workHoursVal, "Work Hours");
            
            await sleep(100);

            const allInputs = Array.from(frame.querySelectorAll('input[type="text"], textarea, select'));
            const vflInput = allInputs[49];
            if (vflInput) {{
                let vflValue = "VFL - Field Safety Observation Card, Yellow Card";
                if (data.cardType === 'Design') vflValue = "VFL - Design for Safety Audit Card, Orange Card";
                else if (data.cardType === 'Office') vflValue = "VFL- Office Safety Audit Card, Green Card";

                log(`Setting VFL Selection (index 49) to: ${{vflValue}}`);
                await setField(49, vflValue, 1000, "VFL Field");
            }}

            await sleep(500);

            const buttons = Array.from(frame.querySelectorAll('button, input[type="button"], input[type="submit"], [role="button"]'));
            if (buttons[2]) {{
                log("Clicking Submit button");
                window.__roamClicked = true;

                // Focus the button first, as some SPAs require focus before clicking
                buttons[2].focus();
                buttons[2].click();
                
                await sleep(2500);
            }} else {{
                log("Error: Submit button not found");
            }}

            log("Automation completed");
            return logs;
        }})().then(
            logs => {{ window.__roamFill = {{ done: true, logs: logs || [] }}; }},
            e => {{ window.__roamFill = {{ done: true, logs: [], error: String(e) }}; }}
        );
        "#,
        json_payload
    );

    tab.evaluate(&script, false)
        .map_err(|e| format!("Form fill script failed to execute: {}. The form may have changed structure since this version was released - check submissions-log.txt in %APPDATA%\\com.roamlogger.dev for details.", e))?;

    // Wait for the form to be filled and Submit clicked (the script pauses
    // for dropdowns to load, so this takes a while), then wait for ROAM's
    // confirmation. Before, the 30-second confirmation wait started while the
    // form was still being filled, so saved records could be reported as
    // unconfirmed.
    let mut fill = serde_json::Value::Null;
    for _ in 0..300 {
        if state.0.load(Ordering::SeqCst) {
            return Err("Submission cancelled".to_string());
        }
        if let Some(v) = tab
            .evaluate("JSON.stringify(window.__roamFill || null)", false)
            .ok()
            .and_then(|r| r.value)
            .and_then(|v| v.as_str().and_then(|t| serde_json::from_str::<serde_json::Value>(t).ok()))
        {
            if v["done"].as_bool() == Some(true) {
                fill = v;
                break;
            }
        }
        thread::sleep(Duration::from_millis(500));
    }
    let clicked = tab
        .evaluate("window.__roamClicked === true", false)
        .ok()
        .and_then(|r| r.value)
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let fill_logs: Vec<String> = fill["logs"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
    for line in &fill_logs {
        submission_log::note_form(line);
    }
    if let Some(e) = fill["error"].as_str() {
        submission_log::note(&format!("Form script error: {}", e));
    }
    submission_log::note(&format!("Submit clicked: {} | Page: {}", if clicked { "yes" } else { "no" }, tab.get_url()));


    // Nothing was submitted: safe for the app to try again.
    if !clicked {
        finish_edge_run(browser, &tab, &user_data_dir, Duration::ZERO);
        let reason = match (fill.is_null(), fill["error"].as_str()) {
            (true, _) => "filling the form did not finish within 150 seconds".to_string(),
            (false, Some(e)) => format!("the form script stopped with an error ({})", e),
            (false, None) => "ROAM's Submit button was not found".to_string(),
        };
        return Err(format!("Nothing was submitted: {}. The form may have changed or loaded slowly.", reason));
    }

    let _ = app_handle.emit(
        "submission-progress",
        "Phase 5/5: Form submitted. Waiting for ROAM server to confirm save (up to 30s)...",
    );

    // Wait for ROAM to confirm the record was saved (up to 30 seconds).
    // The MutationObserver we injected before the form script sets
    // frame.__roamSubmitSuccess = true the instant the toast appears,
    // even if it vanishes immediately.
    let mut submission_confirmed = false;
    for _ in 0..60 {
        if state.0.load(Ordering::SeqCst) {
            return Err("Submission cancelled".to_string());
        }
        let check_flag = tab.evaluate(r#"
            (function() {
                const frameContainer = document.querySelector('#e360Frame');
                if (!frameContainer) return false;
                try {
                    return frameContainer.contentWindow.__roamSubmitSuccess === true;
                } catch(e) {}
                return false;
            })()
        "#, false);
        if let Ok(result) = check_flag {
            if result.value.and_then(|v| v.as_bool()).unwrap_or(false) {
                submission_confirmed = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(500));
    }

    // Always close the Edge browser after submission, regardless of whether
    // the run was headless or visible-fallback. Leaving Edge running was
    // creating zombie processes that held the profile lock and prevented all
    // subsequent Connect/Submit attempts from working.
    //
    // The only exception is debug mode (Ctrl+Shift+Alt+D toggled by the user)
    // where they explicitly want to inspect the browser. In that case we
    // still drop the headless_chrome handle so it stops sending CDP commands,
    // but leave the OS process alive.
    // A confirmed save gets a few seconds to finish its follow-up requests
    // before the browser closes.
    let url_at_end = tab.get_url();
    finish_edge_run(browser, &tab, &user_data_dir, if submission_confirmed { Duration::from_secs(3) } else { Duration::from_secs(1) });

    if submission_confirmed {
        Ok("Record was saved successfully on the ROAM website.".to_string())
    } else {
        Err(format!(
            "The ROAM form was filled and the Submit button was clicked, but the server never returned a 'Record was saved successfully' toast within 30 seconds.\n\nThis can mean:\n  1) The submission actually succeeded but the success toast was missed - please verify on the ROAM website before re-submitting (to avoid a duplicate).\n  2) The submit button click did not land on the right element (form structure may have changed).\n  3) The ROAM server is processing slowly.\n\nCurrent URL: {}",
            url_at_end
        ))
    }
}

#[tauri::command]
async fn submit_to_copilot(_prompt: String, _headless: bool) -> Result<String, String> {
    Err("Copilot fallback is no longer supported.".to_string())
}

#[tauri::command]
async fn get_cached_key(state: State<'_, ApiKeyState>) -> Result<Option<String>, String> {
    Ok(state.0.lock().unwrap().clone())
}

#[tauri::command]
async fn store_api_key(
    key: String,
    state: State<'_, ApiKeyState>,
    app_handle: tauri::AppHandle,
) -> Result<String, String> {
    let trimmed_key = key.trim().to_string();
    // Fast path: the models-list endpoint validates the key without running a model.
    // Any network error or unexpected status falls through to the full check below.
    if let Ok(fast_client) = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(8))
        .local_address(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED))
        .timeout(Duration::from_secs(12))
        .build()
    {
        let fast = fast_client
            .get("https://generativelanguage.googleapis.com/v1beta/models?pageSize=1")
            .header("x-goog-api-key", trimmed_key.as_str())
            .send()
            .await;
        match fast {
            Ok(resp) if resp.status().is_success() => {
                *state.0.lock().unwrap() = Some(trimmed_key.clone());
                if let Ok(path) = app_handle.path().app_data_dir() {
                    let _ = std::fs::create_dir_all(&path);
                    let _ = std::fs::write(path.join("key.cache"), &trimmed_key);
                }
                return Ok("API key validated and stored".to_string());
            }
            Ok(resp) if matches!(resp.status().as_u16(), 400 | 401 | 403) => {
                return Err("Invalid API Key: Authentication failed".to_string());
            }
            _ => {}
        }
    }

    // Validate the API key by making a minimal request
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .local_address(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED))
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| format!("Failed to create HTTP client: {}", e))?;

    let test_request = GeminiRequest {
        contents: vec![GeminiContent {
            parts: vec![GeminiPart {
                text: "Ping".to_string(),
            }],
        }],
        generation_config: Some(GenerationConfig {
            max_output_tokens: Some(1),
            temperature: Some(0.0),
        }),
    };

    let url = gemini_url(&get_gemini_model(&app_handle));
    let response = client
        .post(url)
        .header("x-goog-api-key", trimmed_key.as_str())
        .header("Content-Type", "application/json")
        .json(&test_request)
        .send()
        .await
        .map_err(|e| format!("Connection error: {}", e))?;

    if !response.status().is_success() {
        let status = response.status();
        return match status.as_u16() {
            401 | 403 => Err("Invalid API Key: Authentication failed".to_string()),
            429 => Err("Rate limited: Too many requests. Please wait and try again.".to_string()),
            503 => Err(
                "API error: Model is too busy or overloaded. Please try again later.".to_string(),
            ),
            _ => Err(format!("API validation failed with status: {}", status)),
        };
    }

    *state.0.lock().unwrap() = Some(trimmed_key.clone());

    if let Ok(path) = app_handle.path().app_data_dir() {
        let _ = std::fs::create_dir_all(&path);
        let key_path = path.join("key.cache");
        let _ = std::fs::write(key_path, trimmed_key);
    }

    Ok("API key validated and stored".to_string())
}

// Structs for Gemini API request/response
#[derive(Serialize)]
struct GeminiRequest {
    contents: Vec<GeminiContent>,
    #[serde(rename = "generationConfig")]
    generation_config: Option<GenerationConfig>,
}

#[derive(Serialize, Deserialize)]
struct GeminiContent {
    parts: Vec<GeminiPart>,
}

#[derive(Serialize, Deserialize)]
struct GeminiPart {
    text: String,
}

#[derive(Serialize)]
struct GenerationConfig {
    #[serde(rename = "maxOutputTokens")]
    max_output_tokens: Option<u32>,
    temperature: Option<f32>,
}

#[derive(Deserialize)]
struct GeminiResponse {
    candidates: Vec<GeminiCandidate>,
}

#[derive(Deserialize)]
struct GeminiCandidate {
    content: GeminiContent,
}

fn get_system_instructions() -> String {
    use chrono::Local;
    let now = Local::now();
    let today_str = now.format("%d/%b/%Y").to_string();
    let now_time_str = now.format("%H:%M").to_string();
    let categories = "Access Breach, Barricading, Behaviour / General Conduct, Caught Between, Chemical, Collision, Confined Space, Contact With, Cybersecurity, Electrical, Equipment Failure, Ergonomics / Manual Handling, Excavation, Explosion, Fall from Above, Fall from Above Objects, Fall from Above Slips/Trips/Falls, Fire, Fire Prevention / Protection, Foreign Body, Hazardous Substances, Health/Medical/Disease, Housekeeping, Lifting and Rigging, Lockout/Tagout, Danger Tag/Isolation, Manual Handling, Mobile Equipment, Motor Vehicle, Noise, Over/Near Water, Permit to Work, Personal Protective Equipment, Procedure Breach, Quality Assurance/Quality Control, Security, Sharp Objects, Signage, Stacking Storage, Sustainability, Thermal Stress (Hot / Cold), Travel, Unguarded Equipment, Weather Conditions, Wildlife, Work at Heights, Workstation Ergonomics";

    format!(
        r#"Analyze the following safety observation report and extract the details into strict JSON. 
Today's date is {today_str}. Resolve relative dates (today/yesterday/tomorrow/last week) accordingly.
If a specific date is mentioned (e.g. "13th March"), use that exact date regardless of today's date.
If no date is mentioned, assume it happened today ({today_str}).
If no time is mentioned, use the current local time ({now_time_str}). Never use 12:00 as a placeholder or default; return 12:00 only if the user explicitly says noon, midday or 12:00. Use 24-hour HH:MM.

Instructions:
1. Determine scenario:
   - Scenario A: Greeting only. Action: "isValidObservation": false, "error": "Hello. I am here to help you..."
   - Scenario B: Observation details provided. Action: "isValidObservation": true, "error": "Thank you for your observation. Click Submit Observation to log the ROAM observation.". Populate fields.

2. Fields:
    a. "project": Use the project name or number mentioned. Default: "Hatch Global (Project View)".
    b. "details": Professional FIRST PERSON sentence written from the observer's point of view (e.g., "I observed a colleague walking while texting on the stairs."). Use "I" or "we". Never refer to the observer in the third person.
    c. "action": FIRST PERSON past-tense sentence describing what I did (e.g., "I told the colleague to stop walking while texting.", "I removed the tripping hazard."). If the original action was unsafe, describe an appropriate safe action that I took, also in first person.
    d. "isContractor": "Yes" if contractor/vendor/supplier mentioned, else "No".
    e. "category": MUST match one of: {categories}.
    f. "exactLoc": Capitalized descriptive phrase. Leave as empty string if not mentioned.

Return ONLY JSON:
{{
  "isValidObservation": boolean,
  "error": "string",
  "project": "string",
  "exactLoc": "string",
  "date": "dd/MMM/yyyy" (Today is "{today_str}"),
  "time": "HH:MM",
  "isContractor": "Yes" or "No",
  "isWorkHours": "Yes" or "No",
  "obsType": "Behaviour" or "Condition",
  "obsSafe": "Safe" or "At Risk",
  "officeLoc": "Home office" (if working remotely, or working from or at home), "Site/Client" (if at a client, at a client's office, on a site, construction site, job site, industrial plant, or process plant), else default to "Hatch office",
  "details": "string",
  "action": "string",
  "category": "string",
  "cardType": "Design", "Field", or "Office"
}}"#
    )
}

/// Opens a Teams chat with a colleague (or a group chat with several), with
/// the message typed in and ready for the user to send.
#[tauri::command]
async fn open_teams_chat(app_handle: tauri::AppHandle, email: String, message: String) -> Result<(), String> {
    use tauri_plugin_shell::ShellExt;

    // One address, or several separated by commas for a group chat.
    let emails: Vec<&str> = email.split(',').map(str::trim).filter(|e| !e.is_empty()).collect();
    for e in &emails {
        if !(e.contains('@') && e.chars().all(|c| c.is_ascii_alphanumeric() || "@.-_'+".contains(c))) {
            return Err(format!("\"{}\" is not a valid email address.", e));
        }
    }
    if emails.is_empty() {
        return Err("No email address to open a chat with.".to_string());
    }
    let email = emails.join(",");
    let encode = |s: &str| {
        s.bytes()
            .map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{:02X}", b) })
            .collect::<String>()
    };
    let users: Vec<String> = email.split(',').map(encode).collect();
    let url = format!("https://teams.microsoft.com/l/chat/0/0?users={}&message={}", users.join(","), encode(&message));
    #[allow(deprecated)]
    app_handle
        .shell()
        .open(url, None)
        .map_err(|e: tauri_plugin_shell::Error| e.to_string())
}

#[tauri::command]
async fn send_feedback(app_handle: tauri::AppHandle) -> Result<(), String> {
    use tauri_plugin_shell::ShellExt;

    let version = env!("CARGO_PKG_VERSION");
    let date = chrono::Local::now().format("%Y-%m-%d").to_string();

    // Note: capture_tab is only available in some Tauri 2.0 versions. 
    // If it fails to compile, we use clipboard-manager for the text part.
    // For now, let's stick to opening the email and instructing user to paste 
    // since we cannot reliably automate "CTRL+V" into an external process (Outlook) 
    // via standard Tauri plugins safely without enigo/native-windows-gui.

    let subject = format!("Feedback on Roam Observation Logger v{} - {}", version, date);
    let body = "Please provide your feedback here:\n\n";

    // Pull the feedback recipient from the cached project data file, written
    // by fetch_project_data on app launch. If unavailable for any reason, fall
    // back to a placeholder so the binary contains no Hatch-specific address.
    let cache_path = app_handle
        .path()
        .app_data_dir()
        .ok()
        .map(|p| p.join("project-data-cache.json"));
    let mail_to: String = cache_path
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str::<ProjectData>(&s).ok())
        .and_then(|d| d.feedback_email)
        .unwrap_or_else(|| "feedback@example.com".to_string());
    let mail_to = mail_to.as_str();

    let encode = |s: &str| {
        s.chars()
            .map(|c| {
                if c.is_alphanumeric() || "-_.~".contains(c) {
                    c.to_string()
                } else {
                    format!("%{:02X}", c as u32)
                }
            })
            .collect::<String>()
    };

    let url = format!(
        "mailto:{}?subject={}&body={}",
        mail_to,
        encode(&subject),
        encode(body)
    );

    // 2. Open email app
    #[allow(deprecated)]
    app_handle
        .shell()
        .open(url, None)
        .map_err(|e: tauri_plugin_shell::Error| e.to_string())?;

    Ok(())
}

/// Marker file written after a successful warmup. The warmup is a one-time
/// per-version ritual that submits a deliberately-broken observation in order
/// to populate the Edge profile's SSO/ROAM cookies. Once the marker is written
/// for a given version, the warmup is skipped on every subsequent launch.
#[derive(Serialize, Deserialize, Clone)]
struct WarmupMarker {
    /// App version the warmup was completed against (e.g., "0.4.9")
    version: String,
    /// ISO 8601 timestamp of when warmup completed
    completed_at: String,
    /// How many attempts it took (1, 2, or 3)
    attempts_taken: u32,
    /// True if the safety guard tripped at any point. Investigated by the
    /// developer if this is ever true on a user's machine.
    safety_guard_tripped: bool,
}

/// Resolve the warmup marker file path inside the app data dir.
fn warmup_marker_path(app_handle: &tauri::AppHandle) -> Option<std::path::PathBuf> {
    app_handle
        .path()
        .app_data_dir()
        .ok()
        .map(|p| p.join("warmup-marker.json"))
}

/// The structured config data fetched from SharePoint at runtime.
/// Schema version 2 includes feedback email and ROAM URL so the binary is free
/// of any Hatch-specific strings.
#[derive(Serialize, Deserialize, Clone)]
struct ProjectData {
    #[serde(rename = "schemaVersion")]
    schema_version: u32,
    #[serde(default, rename = "generatedAt")]
    generated_at: Option<String>,
    #[serde(default, rename = "feedbackEmail")]
    feedback_email: Option<String>,
    #[serde(default, rename = "roamFormUrl")]
    roam_form_url: Option<String>,
    #[serde(default, rename = "roamAuthWhitelist")]
    roam_auth_whitelist: Option<String>,
    #[serde(default, rename = "geminiModel")]
    gemini_model: Option<String>,
    /// Sharing link of the SharePoint folder holding shared crews
    #[serde(default, rename = "crewsFolderUrl", skip_serializing_if = "Option::is_none")]
    crews_folder_url: Option<String>,
    /// Every other setting in the file (logsFolderUrl, safetyFocusUrl,
    /// feedbackFolderUrl, ...), kept as is in the cached copy, which is where
    /// they are read from. Without this they were dropped when caching.
    #[serde(flatten)]
    other: serde_json::Map<String, serde_json::Value>,
    projects: Vec<String>,
    cities: Vec<String>,
    streets: Vec<String>,
}

#[derive(Serialize, Clone)]
struct ProjectDataResult {
    data: ProjectData,
    #[serde(rename = "ageDays")]
    age_days: Option<f64>,
    #[serde(rename = "fromCache")]
    from_cache: bool,
}

/// Try downloading the SharePoint JSON file using Edge with the given user-data-dir.
/// Returns Ok(parsed_data) if a complete projects-data.json file appeared in the
/// download folder within the timeout. Returns Err with a description otherwise.
///
/// `headless` true   = run Edge silently in the background (subsequent launches)
/// `headless` false  = run Edge visibly so the user can sign in (first launch / expired cookies)
/// Kept around but unused: previously used to find the user's Downloads folder
/// when Edge ignored --download-default-directory in visible mode. The CDP
/// Browser.setDownloadBehavior call replaces that fragile approach entirely.
#[allow(dead_code)]
fn user_downloads_dir() -> std::path::PathBuf {
    if let Ok(p) = std::env::var("USERPROFILE") {
        return std::path::PathBuf::from(p).join("Downloads");
    }
    std::path::PathBuf::from(r"C:\Users\Default\Downloads")
}

/// Try downloading the SharePoint JSON file using Edge with the given user-data-dir.
/// Returns Ok(parsed_data) if a complete projects-data.json file appeared in either
/// our private download dir (headless) or the user's Downloads folder (visible).
///
/// `headless` true   = run Edge silently in the background (subsequent launches)
/// `headless` false  = run Edge visibly so the user can sign in (first launch / expired cookies)
/// Downloads a OneDrive/SharePoint file by opening its link (with
/// download=1) in Edge with the app's profile, into `download_dir`. Waits for
/// `wanted` (the file's name), or for any finished file when `None`.
/// Returns the downloaded file's path.
pub(crate) fn browser_download(
    edge_exe: &std::path::Path,
    user_data_dir: &std::path::Path,
    download_dir: &std::path::Path,
    sharepoint_url: &str,
    headless: bool,
    timeout_secs: u64,
    wanted: Option<&str>,
) -> Result<std::path::PathBuf, String> {
    // Make sure our private download folder exists and is empty
    let _ = std::fs::create_dir_all(download_dir);
    if let Ok(entries) = std::fs::read_dir(download_dir) {
        for entry in entries.flatten() {
            let _ = std::fs::remove_file(entry.path());
        }
    }

    // Kill any existing Edge using our profile to avoid lock contention
    kill_edge_by_profile(user_data_dir);
    thread::sleep(Duration::from_millis(500));
    let _ = std::fs::remove_file(user_data_dir.join("SingletonLock"));
    let _ = std::fs::remove_file(user_data_dir.join("SingletonCookie"));
    let _ = std::fs::remove_file(user_data_dir.join("SingletonSocket"));

    // Delete any stale DevToolsActivePort so we read the fresh one Edge writes
    let devtools_file = user_data_dir.join("DevToolsActivePort");
    let _ = std::fs::remove_file(&devtools_file);

    let user_data_arg = format!("--user-data-dir={}", user_data_dir.display());

    // CRITICAL CHANGE: we no longer trust --download-default-directory because
    // Edge ignores it in visible mode AND shows a "Open / Save as / Save"
    // prompt the user must click through. Instead we use the Chrome DevTools
    // Protocol command Browser.setDownloadBehavior with behavior=allowAndName
    // which forces every download to silently land in our chosen folder with
    // no prompt, regardless of mode or the user's Edge settings.
    //
    // For that to work we must enable remote debugging at launch (port=0 means
    // Edge picks any free port and writes it to the DevToolsActivePort file).
    let mut cmd = std::process::Command::new(edge_exe);
    cmd.arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-popup-blocking")
        .arg("--disable-extensions")
        .arg("--disable-session-crashed-bubble")
        .arg("--no-restore-state-check")
        .arg("--disable-features=InfiniteSessionRestore,DownloadBubble,DownloadBubbleV2,msDownloadPrompt")
        .arg("--remote-debugging-port=0")
        .arg(&user_data_arg);

    if headless {
        cmd.arg("--headless=new")
            .arg("--disable-gpu")
            .arg("--disable-software-rasterizer")
            .arg("--disable-dev-shm-usage");
    } else {
        // Visible only so the user can sign in: a small window in the corner.
        cmd.args(small_window_args(SMALL_PAGE, SMALL_SCALE));
    }

    // We deliberately do NOT pass the SharePoint URL as a positional argument
    // here, because we need to set the download behaviour via CDP BEFORE the
    // page is navigated. We navigate via CDP after the download policy is set.
    let child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn Edge: {}", e))?;
    let edge_pid = child.id();

    // Wait for Edge to expose its CDP port. The DevToolsActivePort file contains
    // two lines: the port number, and the WebSocket path for the browser endpoint.
    let mut ws_url: Option<String> = None;
    for _ in 0..30 {
        thread::sleep(Duration::from_millis(500));
        if let Ok(content) = std::fs::read_to_string(&devtools_file) {
            let lines: Vec<&str> = content.lines().collect();
            if lines.len() >= 2 {
                ws_url = Some(format!("ws://127.0.0.1:{}{}", lines[0].trim(), lines[1].trim()));
                break;
            }
        }
    }

    let ws_url = match ws_url {
        Some(url) => url,
        None => {
            kill_process_tree(edge_pid);
            kill_edge_by_profile(user_data_dir);
            return Err("Edge did not expose a DevTools port within 15 seconds (browser may have failed to start)".to_string());
        }
    };

    eprintln!("[fetch] Connecting to Edge DevTools at {}", ws_url);

    let browser = match Browser::connect(ws_url) {
        Ok(b) => b,
        Err(e) => {
            kill_process_tree(edge_pid);
            kill_edge_by_profile(user_data_dir);
            return Err(format!("Failed to connect to Edge DevTools: {}", e));
        }
    };

    // Get the initial tab (Edge always has one new-tab page when it starts).
    let tab = match browser.new_tab() {
        Ok(t) => t,
        Err(e) => {
            kill_process_tree(edge_pid);
            kill_edge_by_profile(user_data_dir);
            return Err(format!("Failed to get Edge tab: {}", e));
        }
    };

    // THE KEY CDP CALL: tell Edge to download silently to our private folder.
    // behavior=AllowAndName forces every download to a single deterministic
    // filename (no "(1)" suffix) in the dir we choose, with no prompt.
    let download_path = download_dir.to_string_lossy().to_string();
    let set_behavior = headless_chrome::protocol::cdp::Browser::SetDownloadBehavior {
        behavior: headless_chrome::protocol::cdp::Browser::SetDownloadBehaviorBehaviorOption::Allow,
        browser_context_id: None,
        download_path: Some(download_path.clone()),
        events_enabled: Some(true),
    };

    if let Err(e) = tab.call_method(set_behavior) {
        kill_process_tree(edge_pid);
        kill_edge_by_profile(user_data_dir);
        return Err(format!("Failed to set CDP download behaviour: {}", e));
    }
    eprintln!("[fetch] CDP download behaviour set on tab to: {}", download_path);

    // ALSO set the download behaviour on the BROWSER level - covers any new
    // tabs SharePoint might spawn for the download (e.g. a transient _blank tab
    // from the &download=1 link).
    let browser_set_behavior = headless_chrome::protocol::cdp::Browser::SetDownloadBehavior {
        behavior: headless_chrome::protocol::cdp::Browser::SetDownloadBehaviorBehaviorOption::Allow,
        browser_context_id: None,
        download_path: Some(download_path.clone()),
        events_enabled: Some(true),
    };
    // Use a fresh transport call directly on the browser (not the tab). The
    // headless_chrome API exposes this via call_method on Browser too when
    // Connection is available, but we approximate by calling on the same tab
    // - in CDP the Browser domain commands route to the browser regardless of
    // which target sent them.
    let _ = tab.call_method(browser_set_behavior);
    eprintln!("[fetch] CDP download behaviour also set at browser level");

    // Now navigate to SharePoint. We send the Page.navigate CDP command directly
    // instead of using tab.navigate_to(), because the latter waits for the load
    // event which never fires cleanly when SharePoint redirects through SSO.
    // We don't care about the page actually loading - we only care about the
    // file downloading, which happens regardless of the load event.
    eprintln!("[fetch] Navigating to SharePoint: {}", sharepoint_url);
    let navigate_params = headless_chrome::protocol::cdp::Page::Navigate {
        url: sharepoint_url.to_string(),
        referrer: None,
        transition_Type: None,
        frame_id: None,
        referrer_policy: None,
    };
    match tab.call_method(navigate_params) {
        Ok(_) => eprintln!("[fetch] Navigation command sent (not waiting for load)"),
        Err(e) => {
            kill_process_tree(edge_pid);
            kill_edge_by_profile(user_data_dir);
            return Err(format!("Failed to issue navigate command: {}", e));
        }
    }

    // Let the navigate start and the download policy kick in
    thread::sleep(Duration::from_millis(1500));

    // Listing the download dir contents now so we can see if there are any
    // partial files (e.g. .crdownload) showing the download started.
    if let Ok(entries) = std::fs::read_dir(download_dir) {
        for entry in entries.flatten() {
            eprintln!("[fetch]   downloads dir contains (initial): {}", entry.path().display());
        }
    }

    // Poll our private download folder for projects-data.json. Because we set
    // the CDP download behaviour to allowAndName with a fixed downloadPath,
    // Edge ALWAYS writes here, regardless of mode or user Edge settings.
    eprintln!(
        "[fetch] try_browser_download: starting CDP-driven poll (headless={}, timeout={}s, target_dir={})",
        headless, timeout_secs, download_dir.display()
    );

    // A finished download: the wanted name, or any file that isn't still
    // being written (.crdownload, .tmp).
    let finished = || -> Option<std::path::PathBuf> {
        match wanted {
            Some(name) => Some(download_dir.join(name)).filter(|p| p.exists()),
            None => std::fs::read_dir(download_dir).ok()?.flatten().map(|e| e.path()).find(|p| {
                let n = p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
                !n.ends_with(".crdownload") && !n.ends_with(".tmp") && !n.ends_with(".partial") && std::fs::metadata(p).map(|m| m.len() > 0).unwrap_or(false)
            }),
        }
    };
    let mut found_file: Option<std::path::PathBuf> = None;
    let mut poll_count = 0;
    for _ in 0..(timeout_secs * 2) {
        thread::sleep(Duration::from_millis(500));
        poll_count += 1;
        if let Some(path) = finished() {
            eprintln!("[fetch] Found in private dir (poll #{}): {}", poll_count, path.display());
            thread::sleep(Duration::from_millis(500)); // let write flush
            found_file = Some(path);
            break;
        }
    }

    if found_file.is_none() {
        eprintln!("[fetch] Timed out after {} polls", poll_count);
        if let Ok(entries) = std::fs::read_dir(download_dir) {
            for entry in entries.flatten() {
                eprintln!("[fetch]   Found unrelated file in private dir: {}", entry.path().display());
            }
        }
    }

    // Clean up Edge regardless of outcome
    kill_process_tree(edge_pid);
    kill_edge_by_profile(user_data_dir);

    found_file.ok_or_else(|| format!(
        "Edge did not download {} to {} within {} seconds (CDP download behaviour may have been blocked)",
        wanted.unwrap_or("the file"),
        download_dir.display(),
        timeout_secs
    ))
}

/// Try downloading the SharePoint JSON file using Edge with the given user-data-dir.
fn try_browser_download(
    edge_exe: &std::path::Path,
    user_data_dir: &std::path::Path,
    download_dir: &std::path::Path,
    sharepoint_url: &str,
    headless: bool,
    timeout_secs: u64,
) -> Result<ProjectData, String> {
    let target_file = browser_download(edge_exe, user_data_dir, download_dir, sharepoint_url, headless, timeout_secs, Some("projects-data.json"))?;

    // Read and parse the downloaded file. Edge may still be flushing the write
    // briefly after the file appears, and may even hold the file open for a
    // moment longer for tracking purposes. Retry a few times to handle that.
    let mut last_err = String::new();
    let mut parsed: Option<ProjectData> = None;
    for attempt in 1..=5 {
        thread::sleep(Duration::from_millis(500 * attempt));
        eprintln!(
            "[fetch]   read attempt #{} for {}",
            attempt,
            target_file.display()
        );
        match std::fs::read_to_string(&target_file) {
            Ok(content) => {
                // Strip UTF-8 BOM if present. PowerShell's Set-Content -Encoding UTF8
                // adds a BOM by default, which serde_json refuses to parse.
                let trimmed = content.trim_start_matches('\u{FEFF}');
                match serde_json::from_str::<ProjectData>(trimmed) {
                    Ok(data) => {
                        eprintln!("[fetch]   read+parse OK on attempt #{}", attempt);
                        parsed = Some(data);
                        break;
                    }
                    Err(e) => {
                        last_err = format!(
                            "JSON parse failed on attempt #{}: {} (content len={} bytes, first byte=0x{:02X})",
                            attempt,
                            e,
                            content.len(),
                            content.as_bytes().first().copied().unwrap_or(0)
                        );
                        eprintln!("[fetch]   {}", last_err);
                    }
                }
            }
            Err(e) => {
                last_err = format!("File read failed on attempt #{}: {}", attempt, e);
                eprintln!("[fetch]   {}", last_err);
            }
        }
    }

    let parsed = match parsed {
        Some(p) => p,
        None => {
            // Don't delete the file - leave it so user can see what was downloaded
            return Err(format!(
                "Edge downloaded the file but we could not read/parse it: {}",
                last_err
            ));
        }
    };

    // Remove the file from wherever Edge put it so we don't accumulate stale copies
    let _ = std::fs::remove_file(&target_file);

    Ok(parsed)
}

/// Mutex guarding fetch_project_data against concurrent invocation.
/// React Strict Mode in development calls every useEffect twice, which would
/// otherwise spawn two Edge windows racing to download the same file. The
/// mutex serialises the calls so only one Edge launch happens at a time.
static FETCH_PROJECT_DATA_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> =
    std::sync::OnceLock::new();

/// Fetches the project data JSON from SharePoint by driving Microsoft Edge
/// against the shared edge_profile. Falls back to a visible Edge window if the
/// headless attempt fails (likely because session cookies have expired or this
/// is the first launch). Falls back to the local cache file if even visible
/// Edge cannot fetch the data.
#[tauri::command]
async fn fetch_project_data(app_handle: tauri::AppHandle, background: Option<bool>) -> Result<ProjectDataResult, String> {
    // Serialise concurrent invocations - React Strict Mode double-fires useEffect
    let lock = FETCH_PROJECT_DATA_LOCK.get_or_init(|| tokio::sync::Mutex::new(()));
    let _guard = lock.lock().await;
    let _profile_guard = edge_profile_lock().lock().await;
    let background = background.unwrap_or(false);
    eprintln!("[fetch] fetch_project_data acquired lock, starting work");

    let app_data = app_handle
        .path()
        .app_data_dir()
        .map_err(|e| format!("Failed to get app data dir: {}", e))?;
    let cache_path = app_data.join("project-data-cache.json");
    let download_dir = app_data.join("downloads");
    let user_data_dir = app_data.join("edge_profile");
    let _ = std::fs::create_dir_all(&app_data);
    let _ = std::fs::create_dir_all(&user_data_dir);

    // Determine Edge executable path
    let edge_default =
        std::path::PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe");
    let edge_exe = if edge_default.exists() {
        edge_default
    } else {
        std::path::PathBuf::from("msedge.exe")
    };

    // SharePoint URL from tauri.conf.json
    let config = app_handle.config();
    let url = config
        .plugins
        .0
        .get("config")
        .and_then(|c| c.get("projectDataUrl"))
        .and_then(|u| u.as_str())
        .ok_or_else(|| "projectDataUrl missing in tauri.conf.json".to_string())?
        .to_string();

    // Stage 1: try headless Edge - if cookies are valid this is silent and fast
    let _ = app_handle.emit("activation-debug", "Fetching project list from SharePoint (silent)...");
    let headless_result = try_browser_download(
        &edge_exe,
        &user_data_dir,
        &download_dir,
        &url,
        true,
        20,
    );

    let parsed_data = match headless_result {
        Ok(data) => Some(data),
        Err(headless_err) if background && cache_path.exists() => {
            eprintln!("[fetch] background refresh failed ({}); keeping cached data", headless_err);
            None
        }
        Err(headless_err) => {
            // Stage 2: cookies likely expired - fall back to visible Edge
            let _ = app_handle.emit(
                "activation-debug",
                format!(
                    "First-time SharePoint sign-in needed. A browser window will open - sign in with your Hatch credentials and the window will close automatically. (silent attempt failed: {})",
                    headless_err
                ),
            );
            match try_browser_download(
                &edge_exe,
                &user_data_dir,
                &download_dir,
                &url,
                false,
                90,
            ) {
                Ok(data) => Some(data),
                Err(_visible_err) => None,
            }
        }
    };

    if let Some(data) = parsed_data {
        // Success - cache it and return
        if let Ok(serialized) = serde_json::to_string(&data) {
            let _ = std::fs::write(&cache_path, serialized);
        }
        let _ = app_handle.emit("activation-debug", "Database loaded successfully.");
        return Ok(ProjectDataResult {
            data,
            age_days: Some(0.0),
            from_cache: false,
        });
    }

    // Both browser attempts failed - try local cache
    if let Ok(cached) = std::fs::read_to_string(&cache_path) {
        if let Ok(parsed) = serde_json::from_str::<ProjectData>(&cached) {
            let age_days = std::fs::metadata(&cache_path)
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok())
                .map(|d| d.as_secs_f64() / 86400.0);
            let _ = app_handle.emit(
                "activation-debug",
                format!(
                    "Using cached project list ({} days old) - could not refresh from SharePoint",
                    age_days.map(|d| d.round() as u64).unwrap_or(0)
                ),
            );
            return Ok(ProjectDataResult {
                data: parsed,
                age_days,
                from_cache: true,
            });
        }
    }

    Err(
        "Could not fetch project data from SharePoint and no cache available.\n\nA browser window should have opened for you to sign in. If it did not appear, or if you cancelled the sign-in, please try again on the Hatch corporate network or VPN."
            .to_string(),
    )
}

/// Returns true if the warmup has not been completed for the current binary
/// version. The frontend uses this to decide whether to show the warmup overlay
/// on launch or proceed straight to the main UI.
#[tauri::command]
async fn is_warmup_needed(app_handle: tauri::AppHandle) -> Result<bool, String> {
    let current_version = WARMUP_REVISION;
    let path = match warmup_marker_path(&app_handle) {
        Some(p) => p,
        None => {
            eprintln!("[is_warmup_needed] No marker dir resolved - returning true");
            return Ok(true);
        }
    };
    eprintln!("[is_warmup_needed] Checking marker at: {}", path.display());
    if !path.exists() {
        eprintln!("[is_warmup_needed] Marker file does NOT exist - returning true");
        return Ok(true);
    }
    let content = match std::fs::read_to_string(&path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[is_warmup_needed] Failed to read marker: {} - returning true", e);
            return Ok(true);
        }
    };
    eprintln!("[is_warmup_needed] Marker content read OK ({} bytes)", content.len());
    match serde_json::from_str::<WarmupMarker>(&content) {
        Ok(marker) => {
            let needed = marker.version != current_version;
            eprintln!("[is_warmup_needed] Parsed OK. marker.version='{}' current='{}' needed={}",
                marker.version, current_version, needed);
            Ok(needed)
        }
        Err(e) => {
            eprintln!("[is_warmup_needed] JSON parse failed: {} - returning true", e);
            Ok(true)
        }
    }
}

/// Writes the warmup marker for the current binary version. Called by the
/// frontend after the warmup attempts succeed.
#[tauri::command]
async fn mark_warmup_complete(
    attempts: u32,
    safety_guard_tripped: bool,
    app_handle: tauri::AppHandle,
) -> Result<(), String> {
    let path = warmup_marker_path(&app_handle)
        .ok_or_else(|| "Failed to resolve marker path".to_string())?;
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let marker = WarmupMarker {
        version: WARMUP_REVISION.to_string(),
        completed_at: chrono::Local::now().to_rfc3339(),
        attempts_taken: attempts,
        safety_guard_tripped,
    };
    let serialized = serde_json::to_string_pretty(&marker)
        .map_err(|e| format!("Failed to serialize marker: {}", e))?;
    std::fs::write(&path, serialized)
        .map_err(|e| format!("Failed to write marker: {}", e))?;
    Ok(())
}

/// Network reachability check for ROAM with a 5 second timeout. Used by the
/// frontend's exponential backoff loop to detect when the user is offline.
/// Returns Ok(true) only if ROAM actually responds within the timeout.
#[tauri::command]
async fn warmup_check_network(app_handle: tauri::AppHandle) -> Result<bool, String> {
    let client = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| format!("Failed to create HTTP client: {}", e))?;
    let (roam_url, _) = get_roam_config(&app_handle);
    match client.get(&roam_url).send().await {
        Ok(_) => Ok(true),
        Err(_) => Ok(false),
    }
}

#[tauri::command]
async fn ping_roam(app_handle: tauri::AppHandle) -> Result<bool, String> {
    // Lightweight reachability check for the ROAM server. Returns true if the
    // server responds within 5 seconds (any HTTP status counts as "reachable" -
    // even 401/403 means the server is up, just that we'd need fresh auth).
    // Used on app launch and by the Connect button to give fast feedback
    // without having to spin up a full Edge browser session.
    let _ = app_handle.emit("activation-debug", "Pinging ROAM server...");
    let client = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| format!("Failed to create HTTP client: {}", e))?;
    let (roam_url, _) = get_roam_config(&app_handle);
    match client.get(&roam_url).send().await {
        Ok(_response) => {
            // Successful ping = the existing NTLM auth is still good. Touch
            // the marker file so the "last connected X hours ago" banner
            // shows the time of THIS connection, not the original activation.
            if let Ok(dir) = app_handle.path().app_data_dir() {
                let marker = dir.join("edge_profile").join("activation_success.marker");
                let stamp = chrono::Local::now().to_rfc3339();
                let _ = std::fs::write(&marker, stamp);
            }
            Ok(true)
        }
        Err(e) => {
            if e.is_timeout() {
                Err("ROAM server did not respond within 5 seconds. Check your VPN/network connection.".to_string())
            } else if e.is_connect() {
                Err("Cannot reach the ROAM server. You may not be on the corporate network or VPN.".to_string())
            } else {
                Err(format!("Ping failed: {}", e))
            }
        }
    }
}

#[tauri::command]
async fn has_activation_marker(app_handle: tauri::AppHandle) -> Result<bool, String> {
    let marker_path = app_handle
        .path()
        .app_data_dir()
        .map(|p| p.join("edge_profile").join("activation_success.marker"))
        .map_err(|e| format!("Failed to get app data dir: {}", e))?;
    Ok(marker_path.exists())
}

#[tauri::command]
async fn get_activation_age_hours(
    app_handle: tauri::AppHandle,
) -> Result<Option<f64>, String> {
    let marker_path = app_handle
        .path()
        .app_data_dir()
        .map(|p| p.join("edge_profile").join("activation_success.marker"))
        .map_err(|e| format!("Failed to get app data dir: {}", e))?;

    if !marker_path.exists() {
        return Ok(None);
    }

    let content = std::fs::read_to_string(&marker_path)
        .map_err(|e| format!("Failed to read marker: {}", e))?;

    let timestamp = chrono::DateTime::parse_from_rfc3339(content.trim())
        .map_err(|e| format!("Failed to parse marker timestamp: {}", e))?;

    let age = chrono::Local::now().signed_duration_since(timestamp.with_timezone(&chrono::Local));
    let hours = age.num_seconds() as f64 / 3600.0;
    Ok(Some(hours))
}

#[tauri::command]
async fn clear_api_key(
    state: State<'_, ApiKeyState>,
    app_handle: tauri::AppHandle,
) -> Result<String, String> {
    *state.0.lock().unwrap() = None;

    if let Ok(path) = app_handle.path().app_data_dir() {
        let key_path = path.join("key.cache");
        let _ = std::fs::remove_file(key_path);
    }

    Ok("API key cleared".to_string())
}

#[tauri::command]
async fn chat_with_ai(prompt: String, history: Vec<String>, state: State<'_, ApiKeyState>, app_handle: tauri::AppHandle) -> Result<String, String> {
    // ROAM AI runs on GitHub Copilot; a saved Gemini key is the fallback.
    let gemini_key = state
        .0
        .lock()
        .unwrap()
        .clone()
        .or_else(|| std::env::var("GEMINI_API_KEY").ok())
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty());

    let system_instructions = get_system_instructions();

    let full_context = if history.is_empty() {
        prompt
    } else {
        format!("{}\n{}", history.join("\n"), prompt)
    };

    let ai_text = if copilot::signed_in(&app_handle) {
        match copilot::chat(&app_handle, &system_instructions, &full_context).await {
            Ok(text) => text,
            Err(e) => match &gemini_key {
                Some(key) => {
                    eprintln!("[chat] Copilot failed ({}); trying Gemini", e);
                    gemini_chat(&app_handle, key, &system_instructions, &full_context).await.map_err(|_| e)?
                }
                None => return Err(e),
            },
        }
    } else if let Some(key) = &gemini_key {
        gemini_chat(&app_handle, key, &system_instructions, &full_context).await?
    } else {
        return Err("SIGN_IN: Sign in to switch on ROAM AI.".to_string());
    };

    // Validate the observation flag in Rust before returning to frontend
    if let Ok(mut json_val) = serde_json::from_str::<serde_json::Value>(&ai_text) {
        let is_valid = json_val["isValidObservation"].as_bool().unwrap_or(false);

        if !is_valid {
            // If invalid (Scenario A or B), remove all form-filling data fields from the JSON
            if let Some(obj) = json_val.as_object_mut() {
                let fields_to_remove = [
                    "project",
                    "exactLoc",
                    "date",
                    "time",
                    "isContractor",
                    "isWorkHours",
                    "obsType",
                    "obsSafe",
                    "officeLoc",
                    "details",
                    "action",
                    "category",
                    "cardType",
                ];
                for field in fields_to_remove {
                    obj.remove(field);
                }
            }
            return Ok(json_val.to_string());
        }
    }

    // Safety net: models often return 12:00 as a placeholder when no time was given.
    if let Ok(mut tv) = serde_json::from_str::<serde_json::Value>(&ai_text) {
        let said = full_context.to_lowercase();
        let user_gave_noon = ["noon", "midday", "12:00", "12 pm", "12pm", "12 o", "twelve"].iter().any(|k| said.contains(k));
        let t = tv.get("time").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        let looks_placeholder = t.is_empty() || (t == "12:00" && !user_gave_noon);
        let is_valid_obs = tv.get("isValidObservation").and_then(|v| v.as_bool()).unwrap_or(false);
        if tv.is_object() && is_valid_obs && looks_placeholder {
            tv["time"] = serde_json::Value::String(chrono::Local::now().format("%H:%M").to_string());
            return Ok(tv.to_string());
        }
    }
    Ok(ai_text)
}

/// The Gemini fallback for the ROAM chat; returns the model's text.
async fn gemini_chat(app_handle: &tauri::AppHandle, api_key: &str, system_instructions: &str, full_context: &str) -> Result<String, String> {
    // Build the request payload
    let _legacy_request_body = GeminiRequest {
        contents: vec![GeminiContent {
            parts: vec![GeminiPart {
                text: format!("{}\n\nUser Input: {}", system_instructions, full_context),
            }],
        }],
        generation_config: Some(GenerationConfig {
            max_output_tokens: Some(2048),
            temperature: Some(0.3),
        }),
    };

    // Create HTTP client with timeout
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .local_address(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED))
        .timeout(Duration::from_secs(45))
        .build()
        .map_err(|e| format!("Failed to create HTTP client: {}", e))?;

    // Make the API request with retries for busy status (503)
    let mut model = get_gemini_model(app_handle);
    eprintln!("[chat] Gemini model: {}", model);
    let mut url = gemini_url(&model);
    let max_retry_duration = Duration::from_secs(15);
    let start_time = std::time::Instant::now();

    let gemini_response: GeminiResponse = loop {
        let response = client
            .post(&url)
            .header("x-goog-api-key", api_key)
            .header("Content-Type", "application/json")
            .json(&serde_json::json!({
                "systemInstruction": { "parts": [{ "text": system_instructions }] },
                "contents": [{ "role": "user", "parts": [{ "text": full_context }] }],
                "generationConfig": { "maxOutputTokens": 2048, "responseMimeType": "application/json" }
            }))
            .send()
            .await
            .map_err(|e| format!("API request failed ({}): {}", if e.is_timeout() { "timeout" } else if e.is_connect() { "connect" } else { "other" }, e))?;

        if response.status().is_success() {
            break response
                .json()
                .await
                .map_err(|e| format!("Failed to parse API response: {}", e))?;
        }

        let status = response.status();
        if status.as_u16() == 404 && model != DEFAULT_GEMINI_MODEL {
            eprintln!("[chat] model {} returned 404, retrying with built-in {}", model, DEFAULT_GEMINI_MODEL);
            model = DEFAULT_GEMINI_MODEL.to_string();
            url = gemini_url(&model);
            continue;
        }
        if status.as_u16() == 503 && start_time.elapsed() < max_retry_duration {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            continue;
        }

        let error_text = response
            .text()
            .await
            .unwrap_or_else(|_| "Unknown error".to_string());

        match status.as_u16() {
            404 => return Err(format!("The AI model '{}' is not available (it may have been retired). Please ask your administrator to update the model name.", model)),
            429 => return Err("You have reached the limit of your AI quota. Press CTRL + SHIFT + C to clear the current key and save a new key.".to_string()),
            503 => return Err("This model is currently experiencing high demand. Spikes in demand are usually temporary. Please try again later.".to_string()),
            400 | 401 | 403 if error_text.contains("API_KEY_INVALID") || error_text.contains("API key not valid") => return Err("Your Gemini API key was rejected. Press CTRL + SHIFT + C to clear the saved key, then enter a new one.".to_string()),
            _ => return Err(format!("API returned error {}: {}", status, error_text)),
        }
    };

    // Extract the AI's message
    let ai_text = gemini_response
        .candidates
        .first()
        .and_then(|c| c.content.parts.first())
        .map(|p| p.text.clone())
        .ok_or_else(|| "No response from AI".to_string())?;
    Ok(ai_text)
}

struct ApiKeyState(Mutex<Option<String>>);

#[tauri::command]
async fn transcribe_audio(
    audio_base64: String,
    mime_type: String,
    state: State<'_, ApiKeyState>,
    app_handle: tauri::AppHandle,
) -> Result<String, String> {
    let saved_key = {
        let guard = state.0.lock().unwrap();
        guard.clone()
    };
    let api_key = saved_key.ok_or_else(|| "No API key saved".to_string())?;
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .local_address(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED))
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| format!("Failed to create HTTP client: {}", e))?;
    let body = serde_json::json!({
        "contents": [{ "role": "user", "parts": [
            { "text": "Transcribe this audio exactly as spoken, in English. Return only the transcript text, with no commentary, labels or quotation marks. If there is no speech, return an empty string." },
            { "inlineData": { "mimeType": mime_type, "data": audio_base64 } }
        ]}],
        "generationConfig": { "maxOutputTokens": 2048 }
    });
    let mut model = get_gemini_model(&app_handle);
    for attempt in 0..2 {
        let resp = client
            .post(gemini_url(&model))
            .header("x-goog-api-key", api_key.as_str())
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("Transcription request failed: {}", e))?;
        let status = resp.status();
        if status.as_u16() == 404 && model != DEFAULT_GEMINI_MODEL && attempt == 0 {
            model = DEFAULT_GEMINI_MODEL.to_string();
            continue;
        }
        if !status.is_success() {
            let t = resp.text().await.unwrap_or_default();
            return Err(format!("Transcription failed ({}): {}", status.as_u16(), t.chars().take(200).collect::<String>()));
        }
        let v: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("Failed to parse transcription response: {}", e))?;
        let text = v["candidates"][0]["content"]["parts"]
            .as_array()
            .map(|parts| parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join(""))
            .unwrap_or_default();
        return Ok(text.trim().to_string());
    }
    Err("Transcription failed".to_string())
}

/// The release to go back to from the "What's new" screen (the last one on Gemini).
const PREVIOUS_RELEASE_JSON: &str = "https://github.com/SCombrink/ROAM_Logger/releases/download/v0.6.20/latest.json";

/// Installs the previous version (the updater, pointed at that release and
/// allowed to go back), then restarts the app. Auto-update offers the new
/// version again later; the user chooses when to install it.
#[tauri::command]
async fn revert_to_previous_version(app_handle: tauri::AppHandle) -> Result<(), String> {
    use tauri_plugin_updater::UpdaterExt;
    let url = PREVIOUS_RELEASE_JSON.parse().map_err(|e| format!("{}", e))?;
    let update = app_handle
        .updater_builder()
        .endpoints(vec![url])
        .map_err(|e| e.to_string())?
        .version_comparator(|current, release| release.version != current)
        .build()
        .map_err(|e| e.to_string())?
        .check()
        .await
        .map_err(|e| format!("The previous version could not be reached: {}", e))?
        .ok_or("The previous version is not available.")?;
    update
        .download_and_install(|_, _| {}, || {})
        .await
        .map_err(|e| format!("The previous version could not be installed: {}", e))?;
    app_handle.restart();
}

/// Voice input without Gemini: starts Windows voice typing (Windows + H) in
/// the chat box, which the app has just focused.
#[tauri::command]
fn start_dictation() {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{keybd_event, KEYEVENTF_KEYUP, VK_H, VK_LWIN};
    unsafe {
        keybd_event(VK_LWIN as u8, 0, 0, 0);
        keybd_event(VK_H as u8, 0, 0, 0);
        keybd_event(VK_H as u8, 0, KEYEVENTF_KEYUP, 0);
        keybd_event(VK_LWIN as u8, 0, KEYEVENTF_KEYUP, 0);
    }
}

/// Built-in Gemini model, used when the SharePoint project data has no usable "geminiModel".
const DEFAULT_GEMINI_MODEL: &str = "gemini-3.5-flash-lite";

fn gemini_url(model: &str) -> String {
    format!("https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent", model)
}

/// Reads "geminiModel" from the cached SharePoint project data. Falls back to the
/// built-in default if it is missing, empty, or not a plausible model id.
fn get_gemini_model(app_handle: &tauri::AppHandle) -> String {
    app_handle
        .path()
        .app_data_dir()
        .ok()
        .map(|p| p.join("project-data-cache.json"))
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str::<ProjectData>(s.trim_start_matches('\u{FEFF}')).ok())
        .and_then(|d| d.gemini_model)
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty() && m.len() <= 64 && m.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.' || c == '_'))
        .unwrap_or_else(|| DEFAULT_GEMINI_MODEL.to_string())
}

#[tauri::command]
async fn append_warmup_log(line: String, app_handle: tauri::AppHandle) -> Result<(), String> {
    use std::io::Write;
    let dir = app_handle
        .path()
        .app_data_dir()
        .map_err(|e| format!("Failed to get app data dir: {}", e))?;
    let _ = std::fs::create_dir_all(&dir);
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("warmup_log.txt"))
        .map_err(|e| e.to_string())?;
    let stamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    writeln!(f, "[{}] v{} {}", stamp, env!("CARGO_PKG_VERSION"), line).map_err(|e| e.to_string())
}

#[tauri::command]
async fn get_cached_project_data(app_handle: tauri::AppHandle) -> Result<Option<ProjectDataResult>, String> {
    let path = app_handle
        .path()
        .app_data_dir()
        .map_err(|e| format!("Failed to get app data dir: {}", e))?
        .join("project-data-cache.json");
    let cached = match std::fs::read_to_string(&path) {
        Ok(c) => c,
        Err(_) => return Ok(None),
    };
    let parsed = match serde_json::from_str::<ProjectData>(cached.trim_start_matches('\u{FEFF}')) {
        Ok(p) => p,
        Err(_) => return Ok(None),
    };
    if parsed.projects.is_empty() {
        return Ok(None);
    }
    let age_days = std::fs::metadata(&path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.elapsed().ok())
        .map(|d| d.as_secs_f64() / 86400.0);
    Ok(Some(ProjectDataResult { data: parsed, age_days, from_cache: true }))
}
struct CancellationState(Arc<AtomicBool>);

// ============================================================================
// ROAM Health Check subsystem
//
// Detects whether the ROAM server backend is healthy by driving Edge to the
// new-observation URL and watching for the "Sorry, something went wrong"
// alert popup ROAM shows when its backend is down. The alert is caught by
// overriding window.alert BEFORE navigation. If no alert fires within 10
// seconds AND form fields render, ROAM is considered online.
//
// Runs in parallel with warmup and submission but shares the same
// edge_profile folder, so a mutex gates profile access.
// ============================================================================

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
enum RoamHealthStatus {
    Online,
    Offline,
    Unknown,
}

impl RoamHealthStatus {
    fn as_str(&self) -> &'static str {
        match self {
            RoamHealthStatus::Online => "online",
            RoamHealthStatus::Offline => "offline",
            RoamHealthStatus::Unknown => "unknown",
        }
    }
}

/// Shared mutex to serialize edge_profile access across warmup, submission,
/// AND health check. Prevents Chromium's SingletonLock from causing spurious
/// "profile in use by another process" errors.
static EDGE_PROFILE_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> =
    std::sync::OnceLock::new();

fn edge_profile_lock() -> &'static tokio::sync::Mutex<()> {
    EDGE_PROFILE_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Executes one health check of the ROAM server. Returns:
///   Online  = form loaded with 5+ text/textarea/select fields (no alert)
///   Offline = alert() was called by ROAM's client-side JS
///   Unknown = neither signal appeared within 10 seconds
///
/// Uses headless Edge with the shared edge_profile. Runs in parallel with
/// warmup/submission but coordinated via edge_profile_lock so we never fight
/// for Chromium's SingletonLock.
async fn perform_roam_health_check(app_handle: &tauri::AppHandle) -> RoamHealthStatus {
    let _profile_guard = edge_profile_lock().lock().await;

    eprintln!("[health] Starting ROAM health check");

    let edge_path =
        std::path::PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe");
    let edge_exe = if edge_path.exists() {
        edge_path
    } else {
        std::path::PathBuf::from("msedge.exe")
    };

    let user_data_dir = match app_handle.path().app_data_dir() {
        Ok(p) => p.join("edge_profile"),
        Err(e) => {
            eprintln!("[health] Failed to resolve app_data_dir: {}", e);
            return RoamHealthStatus::Unknown;
        }
    };
    let _ = std::fs::create_dir_all(&user_data_dir);

    kill_edge_by_profile(&user_data_dir);
    thread::sleep(Duration::from_millis(500));
    let _ = std::fs::remove_file(user_data_dir.join("SingletonLock"));
    let _ = std::fs::remove_file(user_data_dir.join("SingletonCookie"));
    let _ = std::fs::remove_file(user_data_dir.join("SingletonSocket"));

    let devtools_file = user_data_dir.join("DevToolsActivePort");
    let _ = std::fs::remove_file(&devtools_file);

    let user_data_arg = format!("--user-data-dir={}", user_data_dir.display());
    let (roam_url, roam_whitelist) = get_roam_config(app_handle);

    let mut cmd = std::process::Command::new(&edge_exe);
    cmd.arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-popup-blocking")
        .arg("--disable-extensions")
        .arg("--disable-session-crashed-bubble")
        .arg("--no-restore-state-check")
        .arg("--disable-features=InfiniteSessionRestore")
        .arg(format!("--auth-server-whitelist={}", roam_whitelist))
        .arg(format!("--auth-negotiate-delegate-whitelist={}", roam_whitelist))
        .arg(&user_data_arg)
        .arg("--remote-debugging-port=0")
        .arg("--headless=new")
        .arg("--disable-gpu")
        .arg("--disable-software-rasterizer")
        .arg("--disable-dev-shm-usage")
        .arg(&roam_url);

    let edge_pid = match cmd.spawn() {
        Ok(child) => child.id(),
        Err(e) => {
            eprintln!("[health] Failed to spawn Edge: {}", e);
            return RoamHealthStatus::Unknown;
        }
    };

    let mut ws_url: Option<String> = None;
    for _ in 0..20 {
        if let Ok(content) = std::fs::read_to_string(&devtools_file) {
            let lines: Vec<&str> = content.lines().collect();
            if lines.len() >= 2 {
                ws_url = Some(format!("ws://127.0.0.1:{}{}", lines[0].trim(), lines[1].trim()));
                break;
            }
        }
        thread::sleep(Duration::from_millis(500));
    }

    let ws_url = match ws_url {
        Some(u) => u,
        None => {
            eprintln!("[health] DevTools port not exposed within 10s");
            kill_process_tree(edge_pid);
            kill_edge_by_profile(&user_data_dir);
            return RoamHealthStatus::Unknown;
        }
    };

    let browser = match Browser::connect(ws_url) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("[health] CDP connect failed: {}", e);
            kill_process_tree(edge_pid);
            kill_edge_by_profile(&user_data_dir);
            return RoamHealthStatus::Unknown;
        }
    };

    thread::sleep(Duration::from_millis(500));

    let tab = {
        let tabs_arc = browser.get_tabs();
        let guard = tabs_arc.lock().unwrap();
        let picked = guard.iter().find(|t| {
            let url = t.get_url();
            url.contains("NetForms") || url.contains("ROAM")
        }).or_else(|| guard.iter().find(|t| {
            let url = t.get_url();
            !url.is_empty() && url != "about:blank" && !url.starts_with("chrome://")
        })).cloned();
        picked
    };

    let tab = match tab {
        Some(t) => t,
        None => {
            eprintln!("[health] No usable tab found");
            kill_process_tree(edge_pid);
            kill_edge_by_profile(&user_data_dir);
            return RoamHealthStatus::Unknown;
        }
    };

    // Override window.alert BEFORE the page can call it. Store any message on
    // a global we can poll. Do NOT invoke the original alert - swallow the
    // popup entirely so it never blocks the page.
    let _ = tab.evaluate(
        r#"
        (function() {
            try {
                window.__roamHealthAlertText = null;
                window.alert = function(msg) {
                    try { window.__roamHealthAlertText = String(msg || ''); } catch(e) {}
                };
            } catch(e) {}
        })()
        "#,
        false,
    );

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut result = RoamHealthStatus::Unknown;

    while std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(500));

        let check = tab.evaluate(
            r#"
            (function() {
                let alertText = null;
                try { alertText = window.__roamHealthAlertText; } catch(e) {}
                let inputCount = 0;
                try {
                    const fc = document.querySelector('#e360Frame');
                    if (fc && fc.contentWindow && fc.contentWindow.document) {
                        const frame = fc.contentWindow.document;
                        inputCount = frame.querySelectorAll('input[type="text"], textarea, select').length;
                    }
                } catch(e) {}
                return JSON.stringify({
                    alert: alertText,
                    inputs: inputCount
                });
            })()
            "#,
            false,
        );

        if let Ok(r) = check {
            if let Some(json_str) = r.value.as_ref().and_then(|v| v.as_str()) {
                if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(json_str) {
                    let alert_text = parsed.get("alert").and_then(|v| v.as_str());
                    let input_count = parsed.get("inputs").and_then(|v| v.as_u64()).unwrap_or(0);

                    if let Some(text) = alert_text {
                        if !text.is_empty() {
                            eprintln!("[health] OFFLINE - alert detected: {}", text);
                            result = RoamHealthStatus::Offline;
                            break;
                        }
                    }

                    if input_count >= 5 {
                        eprintln!("[health] ONLINE - form loaded with {} inputs", input_count);
                        result = RoamHealthStatus::Online;
                        break;
                    }
                }
            }
        }
    }

    if result == RoamHealthStatus::Unknown {
        eprintln!("[health] UNKNOWN - neither signal within 10s (network flake?)");
    }

    kill_process_tree(edge_pid);
    kill_edge_by_profile(&user_data_dir);
    result
}

/// Tauri command: run one health check now, return the result as a string
/// ("online", "offline", or "unknown"). Manual invocation entry point. Later
/// stages will add automatic triggers (after warmup, before AI Send) and
/// event-based frontend updates.
#[tauri::command]
async fn check_roam_health_now(app_handle: tauri::AppHandle) -> Result<String, String> {
    let status = perform_roam_health_check(&app_handle).await;
    Ok(status.as_str().to_string())
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_http::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_os::init())
        .plugin(tauri_plugin_notification::init())
        .manage(ApiKeyState(Mutex::new(None)))
        .manage(CancellationState(Arc::new(AtomicBool::new(false))))
         .invoke_handler(tauri::generate_handler![
            submit_observation,
            submit_to_copilot,
            get_cached_key,
            store_api_key,
            chat_with_ai,
            clear_api_key,
            send_feedback,
            cancel_submission,
            activate_handshake,
            get_activation_age_hours,
            ping_roam,
            has_activation_marker,
            fetch_project_data,
            is_warmup_needed,
            mark_warmup_complete,
            warmup_check_network,
              get_cached_project_data,
              append_warmup_log,
              transcribe_audio,
            warmup_submission,
            check_roam_health_now,
            powerbi::get_cached_observation_counts,
            powerbi::fetch_observation_counts,
            powerbi::search_report_names,
            powerbi::get_cached_leaderboard,
            powerbi::fetch_leaderboard,
            powerbi::match_pasted_people,
            powerbi::fetch_people,
            open_teams_chat,
            crew_export::export_crew_xlsx,
            submission_log::open_submissions_log,
            submission_log::shared_logging_enabled,
            safety_focus::get_safety_focus,
            feedback::feedback_available,
            feedback::submit_feedback,
            presence::presence_available,
            presence::check_in,
            presence::fetch_presence,
            powerbi::get_employee_directory,
            powerbi::refresh_employee_directory,
            safety_focus::refresh_safety_focus,
            crews::shared_crews_available,
            crews::fetch_shared_crews,
            crews::create_shared_crew,
            crews::change_shared_crew,
            powerbi::inspect_powerbi_report,
            copilot::roam_ai_status,
            copilot::roam_ai_prepare,
            copilot::roam_ai_sign_in_start,
            copilot::roam_ai_sign_in_wait,
            copilot::roam_ai_sign_in_cancel,
            copilot::roam_ai_close_sign_in_window,
            copilot::roam_ai_open_sign_in,
            copilot::roam_ai_open_copilot_settings,
            copilot::roam_ai_check,
            copilot::roam_ai_sign_out,
            copilot::roam_ai_log_path,
            start_dictation,
            revert_to_previous_version
        ])
        .setup(|app| {
            use tauri_plugin_global_shortcut::{Code, Modifiers, Shortcut, ShortcutState};

            // Clean up any zombie Edge processes left behind by a previous run.
            // Without this, a stale msedge.exe holding our profile lock causes
            // every subsequent Connect / Submit to silently fail because Edge
            // refuses to start a second instance with the same --user-data-dir.
            kill_zombie_roam_edges();
            remember_screen_size(app.handle());
            let _ = APP_HANDLE.set(app.handle().clone());
            // Older versions kept a form-fill log with what was typed in;
            // the submissions log replaces it without the observation text.
            if let Ok(dir) = app.path().app_data_dir() {
                let _ = std::fs::remove_file(dir.join("submission_log.txt"));
            }
            // Uploads any submission log rows left from an earlier session,
            // once the app has settled.
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(Duration::from_secs(120)).await;
                submission_log::upload_pending(&handle).await;
                feedback::send_pending(&handle, false).await;
            });
            // Every submission phase message also goes into the submissions log.
            app.listen_any("submission-progress", |event| {
                let msg = serde_json::from_str::<String>(event.payload()).unwrap_or_else(|_| event.payload().to_string());
                submission_log::note(&msg);
            });

            if let Some(window) = app.get_webview_window("main") {
                // Room for the form between the two sidebars (months on the
                // left, outbox and sent on the right).
                let _ = window.set_size(LogicalSize::new(1060.0, 1000.0));
            }

            let ctrl_shift_c = Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyC);
            app.handle().plugin(
                tauri_plugin_global_shortcut::Builder::new()
                    .with_handler(move |app_handle, shortcut, event| {
                        if shortcut == &ctrl_shift_c && event.state() == ShortcutState::Pressed {
                            let key_state = app_handle.state::<ApiKeyState>();
                            *key_state.0.lock().unwrap() = None;
                            if let Ok(path) = app_handle.path().app_data_dir() {
                                let _ = std::fs::remove_file(path.join("key.cache"));
                            }
                            let _ = app_handle.emit("api-key-cleared", ());
                        }
                    })
                    .build(),
            )?;

            let app_handle = app.handle();
            let key_state = app_handle.state::<ApiKeyState>();
            if let Ok(path) = app_handle.path().app_data_dir() {
                let cache_path = path.join("key.cache");
                if let Ok(cached) = std::fs::read_to_string(cache_path) {
                    *key_state.0.lock().unwrap() = Some(cached.trim().to_string());
                }
            }
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
