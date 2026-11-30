// The safety focus shown in the empty chat area: an HTML page the Health &
// Safety team keeps in a SharePoint file they edit themselves. Its sharing
// link is "safetyFocusUrl" (project data, or tauri.conf.json).
//
// The app shows the copy it saved last time straight away, then downloads
// the file in the background with the user's signed-in Edge (the same way as
// the project list); if it changed, the new copy is saved and the screen
// cross-fades to it. The page
// is shown in a sandbox with no scripts, so it can only show content.

use tauri::Manager;

use serde_json::json;

use crate::crews::{link_setting, with_page, Ready};

const CACHE: &str = "safety-focus.html";
/// Larger than any sensible page; stops a wrong link filling the screen.
const MAX_BYTES: usize = 1_500_000;

/// The copy saved last time, if any.
#[tauri::command]
pub fn get_safety_focus(app_handle: tauri::AppHandle) -> Option<String> {
    let dir = app_handle.path().app_data_dir().ok()?;
    std::fs::read_to_string(dir.join(CACHE)).ok().filter(|t| !t.trim().is_empty())
}

fn note(dir: &std::path::Path, msg: &str) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("safety-focus-log.txt")) {
        let _ = writeln!(f, "{} {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), msg);
    }
}

/// Reads the file's content inside the user's signed-in SharePoint page, so
/// it works however SharePoint would show the file (it previews .html and
/// .json files rather than downloading them):
/// 1. SharePoint's sharing-link API (/_api/v2.0/shares/u!<link>) gives the
///    file's own download address, and the content is read from there;
/// 2. otherwise the link itself is fetched with download=1.
const READ_JS: &str = r#"
const b64 = btoa(unescape(encodeURIComponent(A.link))).replace(/=+$/, '').replace(/\//g, '_').replace(/\+/g, '-');
const tries = [];
const looksLikeSharePointPage = t => /_spPageContextInfo|g_fabricHost|<title>\s*Sign in/i.test(t);
async function viaShares() {
  const api = `${location.origin}/_api/v2.0/shares/u!${b64}/driveItem`;
  const r = await fetch(api, { credentials: 'include', cache: 'no-store', headers: { Accept: 'application/json' } });
  if (!r.ok) { tries.push('sharing-link API ' + r.status); return null; }
  const item = await r.json();
  const url = item['@content.downloadUrl'] || item['@microsoft.graph.downloadUrl'];
  const c = url ? await fetch(url, { cache: 'no-store' }) : await fetch(api + '/content', { credentials: 'include', cache: 'no-store' });
  if (!c.ok) { tries.push('file content ' + c.status); return null; }
  return { name: item.name || '', via: 'sharing-link API', text: await c.text() };
}
async function viaLink() {
  const u = new URL(A.link); u.searchParams.set('download', '1');
  const r = await fetch(u.toString(), { credentials: 'include', cache: 'no-store' });
  const t = await r.text();
  if (!r.ok || looksLikeSharePointPage(t)) { tries.push('link ' + r.status + (r.ok ? ' (a SharePoint page, not the file)' : '')); return null; }
  return { name: '', via: 'link', text: t };
}
let got = null;
try { got = await viaShares(); } catch (e) { tries.push('sharing-link API: ' + e); }
if (!got) { try { got = await viaLink(); } catch (e) { tries.push('link: ' + e); } }
return JSON.stringify(got ? { ok: true, name: got.name, via: got.via, text: got.text } : { ok: false, tries: tries.join('; ') });
"#;

/// Fetches the file and returns it if it differs from the saved copy
/// (None when unchanged, or when no link is set). Runs in the app's hidden
/// Edge with the user's sign-in; never opens a window. Each step goes to
/// safety-focus-log.txt in the app data folder.
#[tauri::command]
pub async fn refresh_safety_focus(app_handle: tauri::AppHandle) -> Result<Option<String>, String> {
    let dir = app_handle.path().app_data_dir().map_err(|e| e.to_string())?;
    let _ = std::fs::create_dir_all(&dir);
    let Some(link) = link_setting(&app_handle, "safetyFocusUrl") else {
        note(&dir, "No safetyFocusUrl in the project data: showing the built-in page.");
        return Ok(None);
    };
    note(&dir, &format!("Fetching {}", link));
    let origin = link.split('/').take(3).collect::<Vec<_>>().join("/") + "/";
    let read_link = link.clone();
    let result = with_page(&app_handle, origin, Ready::Site, false, false, move |s| {
        let mut r = s.run(READ_JS, json!({ "link": read_link }))?;
        if r["ok"].as_bool() != Some(true) {
            // The first time, opening the sharing link grants access to the file.
            let first = r["tries"].as_str().unwrap_or_default().to_string();
            s.visit(&read_link, 8);
            r = s.run(READ_JS, json!({ "link": read_link }))?;
            if r["ok"].as_bool() != Some(true) {
                return Err(format!("SharePoint did not give the file ({}; after opening the link: {})", first, r["tries"].as_str().unwrap_or_default()));
            }
        }
        Ok(r)
    })
    .await;
    let r = match result {
        Ok(r) => r,
        Err(e) => {
            note(&dir, &format!("Failed: {} (check the link is the file's sharing link, shared with people in the company)", e));
            return Err(e);
        }
    };
    let text = r["text"].as_str().unwrap_or_default().trim_start_matches('\u{FEFF}').to_string();
    note(&dir, &format!("Read {} through the {} ({} characters)", r["name"].as_str().filter(|n| !n.is_empty()).unwrap_or("the file"), r["via"].as_str().unwrap_or("?"), text.len()));
    if text.len() > MAX_BYTES || !text.contains('<') {
        note(&dir, "Not used: the file is not an HTML page.");
        return Err("The safety focus file is not an HTML page.".to_string());
    }
    if std::fs::read_to_string(dir.join(CACHE)).ok().as_deref() == Some(text.as_str()) {
        note(&dir, "Unchanged since last time.");
        return Ok(None);
    }
    std::fs::write(dir.join(CACHE), &text).map_err(|e| e.to_string())?;
    note(&dir, "Saved: the new version shows now and on the next launches.");
    Ok(Some(text))
}
