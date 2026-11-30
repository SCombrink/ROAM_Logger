import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { open } from "@tauri-apps/plugin-shell";
import defaultFocus from "./safety-focus-default.html?raw";

// The monthly safety focus: a page the Health & Safety team edit in their
// own SharePoint file (see safety_focus.rs). The copy saved last time shows
// at once; a newer one, fetched in the background once the app's start-up
// downloads are done, cross-fades in. Pages run in a sandbox without
// scripts, so they can only show content; their links open in the browser.

const FADE_MS = 800;
/** The newer version is looked for once per launch. */
let refreshStarted = false;

interface Layer { key: number; html: string; shown: boolean }

export function SafetyFocus() {
  const [layers, setLayers] = useState<Layer[]>([]);
  const current = useRef("");

  const show = (html: string) => {
    if (!html || html === current.current) return;
    const first = !current.current;
    current.current = html;
    // The new page goes on top, hidden until it has loaded.
    setLayers(prev => [...prev.slice(-1), { key: Date.now(), html, shown: first }]);
  };
  // Links in the page open in the user's browser. The page itself can't
  // run scripts (sandbox without allow-scripts); allow-same-origin only lets
  // the app see which link was clicked.
  const wireLinks = (frame: HTMLIFrameElement) => {
    const doc = frame.contentDocument;
    if (!doc) return;
    doc.addEventListener("click", e => {
      const a = (e.target as Element | null)?.closest?.("a[href]") as HTMLAnchorElement | null;
      if (!a) return;
      e.preventDefault();
      const href = a.href;
      if (/^(https?:|mailto:)/i.test(href)) open(href).catch(err => console.error("Could not open link", err));
    });
  };
  const loaded = (key: number) => {
    setLayers(prev => prev.map(l => (l.key === key ? { ...l, shown: true } : l)));
    // Once faded in, the page underneath is no longer needed.
    window.setTimeout(() => setLayers(prev => prev.filter(l => l.key >= key)), FADE_MS + 100);
  };

  useEffect(() => {
    invoke<string | null>("get_safety_focus").then(saved => show(saved || defaultFocus), () => show(defaultFocus));
    // Look for a newer version once per launch, after the project list has
    // downloaded (it holds the file's link, and the app's Edge is free again).
    const refresh = () => {
      if (refreshStarted) return;
      refreshStarted = true;
      invoke<string | null>("refresh_safety_focus").then(fresh => { if (fresh) show(fresh); }, () => { /* keep the saved copy */ });
    };
    // A manual check (debug menu) hands over the new page.
    const manual = (e: Event) => show(String((e as CustomEvent).detail || ""));
    window.addEventListener("roam-safety-focus", manual);
    if ((window as unknown as { roamProjectDataReady?: boolean }).roamProjectDataReady) refresh();
    else window.addEventListener("roam-project-data", refresh, { once: true });
    return () => { window.removeEventListener("roam-project-data", refresh); window.removeEventListener("roam-safety-focus", manual); };
  }, []); // eslint-disable-line react-hooks/exhaustive-deps

  return (
    <div aria-label="Safety focus" style={{ position: "absolute", inset: 0, overflow: "hidden", backgroundColor: "#2F3C46" }}>
      {layers.map(l => (
        <iframe
          key={l.key}
          title="Safety focus"
          srcDoc={l.html}
          sandbox="allow-same-origin"
          onLoad={e => { wireLinks(e.currentTarget); loaded(l.key); }}
          style={{ position: "absolute", inset: 0, width: "100%", height: "100%", border: "none", opacity: l.shown ? 1 : 0, transition: `opacity ${FADE_MS}ms ease`, pointerEvents: l.shown ? "auto" : "none" }}
        />
      ))}
    </div>
  );
}
