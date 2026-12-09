// Diagnostic capture for submissions: only in a build made with the
// ROAM_DIAGNOSTICS environment variable set (a test build, never a normal
// release). Behaviour is unchanged; around ROAM's Submit step the app saves
// what the page looked like, into
//   %APPDATA%\com.roamlogger.dev\diagnostics\<date-time>\
// - summary.txt: every button on the form (position, text, id, ...), which
//   one the app clicked, the fill log, pop-ups, errors and network requests
// - <step>.png: screenshots before Submit, just after, and later
// - <step>-form.html / <step>-page.html: the complete form and page
// - <step>.json: everything above as data

use serde_json::Value;
use std::path::PathBuf;
use tauri::Manager;

pub const ENABLED: bool = option_env!("ROAM_DIAGNOSTICS").is_some();

/// Set up in the ROAM page before the form is filled: keeps a record of
/// pop-ups (alert/confirm, with their answer), console errors and failed
/// script errors, in the page and in the form frame.
pub const HOOKS_JS: &str = r#"(() => {
  const hook = (w, where) => {
    if (!w || w.__roamDiagHooked) return;
    w.__roamDiagHooked = true;
    const rec = (top.__roamDiagEvents = top.__roamDiagEvents || []);
    const t = () => new Date().toISOString();
    const oc = w.confirm, oa = w.alert;
    w.confirm = function (m) { const r = oc.call(w, m); rec.push({ t: t(), where, kind: 'confirm', message: String(m), answer: r }); return r; };
    w.alert = function (m) { rec.push({ t: t(), where, kind: 'alert', message: String(m) }); return oa.call(w, m); };
    const oe = w.console && w.console.error;
    if (oe) w.console.error = function (...a) { rec.push({ t: t(), where, kind: 'console.error', message: a.map(String).join(' ').slice(0, 500) }); return oe.apply(w.console, a); };
    w.addEventListener('error', e => rec.push({ t: t(), where, kind: 'error', message: String(e.message || e).slice(0, 500) }));
    w.addEventListener('beforeunload', () => rec.push({ t: t(), where, kind: 'beforeunload', message: w.location.href }));
    w.addEventListener('hashchange', () => rec.push({ t: t(), where, kind: 'hashchange', message: w.location.href }));
  };
  hook(window, 'page');
  try { const f = document.querySelector('#e360Frame'); if (f && f.contentWindow) hook(f.contentWindow, 'form'); } catch (e) {}
  window.__roamDiagMode = true;
  return true;
})()"#;

/// Everything about the page at this moment, as JSON.
const SNAPSHOT_JS: &str = r#"JSON.stringify((() => {
  const cap = (s, n) => (s && s.length > n ? s.slice(0, n) + '\n<!-- cut at ' + n + ' characters -->' : s || '');
  const vis = el => !!(el.offsetWidth || el.offsetHeight || el.getClientRects().length);
  const describe = (b, i) => {
    const r = b.getBoundingClientRect();
    return { i, tag: b.tagName, type: b.type || '', text: (b.innerText || b.value || '').trim().replace(/\s+/g, ' ').slice(0, 100),
      id: b.id || '', cls: String(b.className || '').slice(0, 150), aria: b.getAttribute('aria-label') || '', title: b.title || '',
      disabled: !!b.disabled || b.getAttribute('aria-disabled') === 'true', visible: vis(b),
      rect: [Math.round(r.x), Math.round(r.y), Math.round(r.width), Math.round(r.height)] };
  };
  const out = { at: new Date().toISOString(), pageUrl: location.href, readyState: document.readyState };
  const f = document.querySelector('#e360Frame');
  out.frameFound = !!f;
  let doc = null;
  try { doc = f && f.contentDocument; } catch (e) { out.frameError = String(e); }
  if (doc) {
    out.frameUrl = doc.location ? doc.location.href : '';
    out.buttons = Array.from(doc.querySelectorAll('button, input[type="button"], input[type="submit"], [role="button"]')).map(describe);
    out.clickedIndex = typeof window.__roamDiagChosen === 'number' ? window.__roamDiagChosen : null;
    out.clicked = out.clickedIndex != null && out.clickedIndex >= 0 ? out.buttons[out.clickedIndex] || null : null;
    out.messages = Array.from(doc.querySelectorAll('[role="alert"], [role="status"], .toast, [class*="toast"], [class*="Toast"], [class*="message"], [class*="Message"], [class*="error"], [class*="Error"], .modal, [role="dialog"]'))
      .filter(vis).map(e => (e.innerText || '').trim().replace(/\s+/g, ' ').slice(0, 300)).filter(Boolean).slice(0, 40);
    out.invalidFields = Array.from(doc.querySelectorAll(':invalid, [aria-invalid="true"], .is-invalid, .ng-invalid'))
      .filter(vis).map(e => (e.name || e.id || e.getAttribute('aria-label') || e.tagName)).slice(0, 40);
    out.formHtml = cap(doc.documentElement.outerHTML, 4000000);
    try {
      out.formRequests = doc.defaultView.performance.getEntriesByType('resource').slice(-80)
        .map(r => ({ url: r.name.slice(0, 300), type: r.initiatorType, status: r.responseStatus || null, ms: Math.round(r.duration), startMs: Math.round(r.startTime) }));
    } catch (e) {}
  }
  out.pageRequests = performance.getEntriesByType('resource').slice(-60)
    .map(r => ({ url: r.name.slice(0, 300), type: r.initiatorType, status: r.responseStatus || null, ms: Math.round(r.duration), startMs: Math.round(r.startTime) }));
  out.events = window.__roamDiagEvents || [];
  out.submitSuccessFlag = (() => { try { return f.contentWindow.__roamSubmitSuccess === true; } catch (e) { return null; } })();
  out.pageHtml = cap(document.documentElement.outerHTML, 2000000);
  return out;
})())"#;

pub struct Diag {
    dir: PathBuf,
    summary: Vec<String>,
}

impl Diag {
    pub fn start(app: &tauri::AppHandle) -> Option<Diag> {
        if !ENABLED {
            return None;
        }
        let dir = app
            .path()
            .app_data_dir()
            .ok()?
            .join("diagnostics")
            .join(chrono::Local::now().format("%Y-%m-%d_%H-%M-%S").to_string());
        std::fs::create_dir_all(&dir).ok()?;
        let mut d = Diag { dir, summary: Vec::new() };
        d.line(&format!("ROAM Logger {} diagnostic capture", env!("CARGO_PKG_VERSION")));
        d.line(&format!("Started {}", chrono::Local::now().to_rfc3339()));
        Some(d)
    }

    pub fn line(&mut self, s: &str) {
        self.summary.push(s.to_string());
        let _ = std::fs::write(self.dir.join("summary.txt"), self.summary.join("\n"));
    }

    /// Screenshot, form and page HTML and a data file for this step.
    pub fn snapshot(&mut self, tab: &headless_chrome::Tab, step: &str) {
        if let Ok(png) = tab.capture_screenshot(headless_chrome::protocol::cdp::Page::CaptureScreenshotFormatOption::Png, None, None, true) {
            let _ = std::fs::write(self.dir.join(format!("{}.png", step)), png);
        }
        let data: Value = tab
            .evaluate(SNAPSHOT_JS, false)
            .ok()
            .and_then(|r| r.value)
            .and_then(|v| v.as_str().and_then(|t| serde_json::from_str(t).ok()))
            .unwrap_or_else(|| serde_json::json!({ "error": "the page did not answer" }));
        if let Some(h) = data["formHtml"].as_str() {
            let _ = std::fs::write(self.dir.join(format!("{}-form.html", step)), h);
        }
        if let Some(h) = data["pageHtml"].as_str() {
            let _ = std::fs::write(self.dir.join(format!("{}-page.html", step)), h);
        }
        let mut slim = data.clone();
        if let Some(o) = slim.as_object_mut() {
            o.remove("formHtml");
            o.remove("pageHtml");
        }
        let _ = std::fs::write(self.dir.join(format!("{}.json", step)), serde_json::to_string_pretty(&slim).unwrap_or_default());

        // Readable summary of this step.
        self.line("");
        self.line(&format!("=== {} ({}) ===", step, data["at"].as_str().unwrap_or("")));
        self.line(&format!("Page: {}", data["pageUrl"].as_str().unwrap_or("?")));
        self.line(&format!("Form frame: {} {}", if data["frameFound"].as_bool() == Some(true) { "found" } else { "NOT found" }, data["frameUrl"].as_str().unwrap_or("")));
        if let Some(buttons) = data["buttons"].as_array() {
            let chosen = data["clickedIndex"].as_i64();
            self.line(&format!(
                "Buttons on the form ({}); the app clicks: {}",
                buttons.len(),
                match chosen { Some(i) if i >= 0 => format!("number {}", i), Some(_) => "none (no Submit button found)".into(), None => "not chosen yet".into() }
            ));
            for b in buttons {
                self.line(&format!(
                    "  [{}]{} {} \"{}\" id={} aria=\"{}\" title=\"{}\" {}{} at {}",
                    b["i"],
                    if chosen.is_some() && b["i"].as_i64() == chosen { " <== CLICKED" } else { "" },
                    b["tag"].as_str().unwrap_or(""),
                    b["text"].as_str().unwrap_or(""),
                    b["id"].as_str().unwrap_or(""),
                    b["aria"].as_str().unwrap_or(""),
                    b["title"].as_str().unwrap_or(""),
                    if b["visible"].as_bool() == Some(true) { "visible" } else { "hidden" },
                    if b["disabled"].as_bool() == Some(true) { " disabled" } else { "" },
                    b["rect"]
                ));
            }
        }
        for key in ["messages", "invalidFields"] {
            if let Some(a) = data[key].as_array().filter(|a| !a.is_empty()) {
                self.line(&format!("{}: {}", key, a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(" | ")));
            }
        }
        if let Some(ev) = data["events"].as_array().filter(|a| !a.is_empty()) {
            self.line("Pop-ups, navigation and errors so far:");
            for e in ev {
                self.line(&format!("  {} [{}] {}: {}{}", e["t"].as_str().unwrap_or(""), e["where"].as_str().unwrap_or(""), e["kind"].as_str().unwrap_or(""), e["message"].as_str().unwrap_or(""),
                    if e["answer"].is_null() { String::new() } else { format!(" -> answered {}", e["answer"]) }));
            }
        }
        self.line(&format!("Success flag ('saved successfully' seen): {}", data["submitSuccessFlag"]));
    }

    pub fn finish(&mut self, result: &str) {
        self.line("");
        self.line(&format!("Result: {}", result));
        self.line(&format!("Folder: {}", self.dir.display()));
    }
}

/// Opens the diagnostics folder in Explorer.
#[tauri::command]
pub fn open_diagnostics_folder(app_handle: tauri::AppHandle) -> Result<(), String> {
    let dir = app_handle.path().app_data_dir().map_err(|e| e.to_string())?.join("diagnostics");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    std::process::Command::new("explorer").arg(dir).spawn().map_err(|e| e.to_string())?;
    Ok(())
}

/// Whether this build captures diagnostics (shown in the debug menu).
#[tauri::command]
pub fn diagnostics_enabled() -> bool {
    ENABLED
}
