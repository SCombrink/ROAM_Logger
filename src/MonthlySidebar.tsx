import { useEffect, useState } from "react";
import { displayName, MONTHLY_TARGET, tierFor, type MonthTier, type RankRow } from "./observationStats";
import { CheckIcon, ChevronIcon, CloseIcon, CopyIcon, DownloadIcon, NudgeIcon, PlusIcon, RefreshIcon, SearchIcon, SpinnerIcon, TrophyIcon, UsersIcon } from "./icons";

const MONTH_NAMES = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
const MONTH_FULL_NAMES = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];

// Status colours, matched to the app's existing green "Activated" button.
const STATUS = { none: "#CF222E", partial: "#BC5A00", met: "#1A7F37" };
/** Leaderboard data older than this is shown as out of date. */
const STALE_HOURS = 24;

// Secret easter egg: a month with CELEBRATION_THRESHOLD+ observations gets its
// own celebration emoji and animation. Click the card for a burst.
const CELEBRATIONS: { emoji: string; anim: string }[] = [
  { emoji: "🎉", anim: "pop" },
  { emoji: "🥳", anim: "bounce" },
  { emoji: "🎊", anim: "swing" },
  { emoji: "🙌", anim: "tada" },
  { emoji: "🏆", anim: "jelly" },
  { emoji: "🔥", anim: "heartbeat" },
  { emoji: "💪", anim: "wiggle" },
  { emoji: "🚀", anim: "launch" },
  { emoji: "🌟", anim: "starspin" },
  { emoji: "👏", anim: "clap" },
  { emoji: "🎈", anim: "float" },
  { emoji: "💯", anim: "flip" },
];

// Burst directions (px) for the click celebration.
const BURST = [[-34, -10], [-20, -16], [-6, -18], [10, -16], [-28, 8], [-12, 12]];

const COLLAPSE_KEY = "roam_month_sidebar_collapsed";

/** Subset of App's theme colours the sidebar draws with. */
export interface SidebarColors {
  surface: string; border: string; text: string; text_muted: string; primary: string;
  input_bg: string; card_bg: string; debug_bg: string; debug_border: string; debug_text: string;
}

interface MonthlySidebarProps {
  year: number;
  /** Reports the sidebar's width, so notifications can sit beside it */
  onWidth?: (px: number) => void;
  /** 12 counts, January to December */
  counts: number[];
  /** Per month: submitted from this app but not yet verified (shown in blue) */
  pending?: number[];
  now: Date;
  colors: SidebarColors;
  /** Shown only while the sidebar runs on sample data */
  onShuffle?: () => void;
  /** Present once real counts are available from the Power BI report */
  live?: {
    /** The user's own name, detected from their sign-in ("" until found) */
    observer: string;
    /** True once counts for the person shown have arrived */
    hasData: boolean;
    /** Opens the colleague search */
    onLookup: () => void;
    /** Opens "My crew" */
    onOpenCrew: () => void;
    crewSize: number;
    /** Set while showing a colleague's counts instead of the user's own */
    viewing: { name: string; loading: boolean; error: string; onClear: () => void; inCrew: boolean; onAddToCrew: () => void } | null;
    updatedLabel: string;
    loading: boolean;
    error: string;
    onRefresh: () => void;
  };
  /** Leaderboard for the user's location or discipline (official data) */
  board?: {
    scope: string;
    options: { value: string; label: string }[];
    onScope: (scope: string) => void;
    monthLabel: string;
    top: RankRow[];
    me: RankRow | null;
    total: number;
    onTarget: number;
    complete: boolean;
    loading: boolean;
    error: string;
    updatedLabel: string;
    /** When the shown data was fetched (ISO), or null if never */
    updatedAt: string | null;
    onRefresh: () => void;
    /** Called when the leaderboard is opened (to load it if needed) */
    onOpen: () => void;
    /** Shows that person's months */
    onPick: (name: string) => void;
    /** Set while the user's own group is not known yet, e.g. "your reporting location" */
    waitingFor: string;
    /** Crew is selected but empty: explain how to add people */
    crewHint?: boolean;
    /** Opens "My crew" (shown when the crew leaderboard is selected) */
    onManageCrew?: () => void;
    /** Crew board: who can be nudged ("ready") or was nudged recently ("sent") */
    nudge?: (row: RankRow) => "ready" | "sent" | null;
    onNudge?: (row: RankRow) => void;
    /** Crew board: copy the names to share, and export the year to Excel */
    onCopyCrew?: () => void;
    onExportCrew?: () => void;
    /** Shared crews: a line under the list, e.g. "You're following this crew" */
    note?: string;
    /** Label of the manage button (default "Manage crew") */
    manageLabel?: string;
    /** Shared crew the user only follows: ask its admins to add them */
    onAskJoin?: () => void;
  };
}

// Submitted but not yet verified.
const PENDING_BLUE = "#2F81F7";

export function MonthlySidebar({ year, counts, pending, now, colors, onShuffle, live, board, onWidth }: MonthlySidebarProps) {
  const [view, setView] = useState<"months" | "board">("months");
  const showBoard = view === "board" && !!board;
  const [collapsed, setCollapsed] = useState(() => {
    try { return localStorage.getItem(COLLAPSE_KEY) === "1"; } catch { return false; }
  });
  useEffect(() => { onWidth?.(collapsed ? 30 : 244); }, [collapsed]); // eslint-disable-line react-hooks/exhaustive-deps
  const [burstMonth, setBurstMonth] = useState<number | null>(null);

  useEffect(() => {
    try { localStorage.setItem(COLLAPSE_KEY, collapsed ? "1" : "0"); } catch { /* storage unavailable */ }
  }, [collapsed]);

  useEffect(() => {
    if (burstMonth === null) return;
    const id = window.setTimeout(() => setBurstMonth(null), 1000);
    return () => window.clearTimeout(id);
  }, [burstMonth]);

  const currentYear = now.getFullYear();
  // Until the user picks their name from the report, nothing is scored yet.
  const awaitingName = !!live && (!live.observer || !live.hasData);
  const lastMonth = awaitingName ? -1 : year === currentYear ? now.getMonth() : year < currentYear ? 11 : -1;
  const isThisYear = year === currentYear;
  const thisMonthCount = isThisYear ? counts[now.getMonth()] : 0;
  const yearTotal = counts.reduce((a, b) => a + b, 0);

  const panel = { border: `1px solid ${colors.border}`, borderRadius: "8px", backgroundColor: colors.card_bg, overflow: "hidden" as const, position: "sticky" as const, top: "16px", flexShrink: 0, height: "calc(100vh - 32px)", boxSizing: "border-box" as const, display: "flex", flexDirection: "column" as const };
  const smallBtn = { padding: "2px 6px", border: `1px solid ${colors.border}`, borderRadius: "4px", backgroundColor: colors.input_bg, color: colors.text, fontWeight: "bold" as const, fontSize: "11px", cursor: "pointer" };
  const chevronBtn = { width: "20px", height: "20px", padding: 0, border: "none", borderRadius: "4px", background: "none", color: colors.text_muted, cursor: "pointer", display: "flex", alignItems: "center", justifyContent: "center" };
  const statusColor = (tier: MonthTier) => tier === "none" ? STATUS.none : tier === "partial" ? STATUS.partial : STATUS.met;

  if (collapsed) {
    return (
      <div style={{ ...panel, width: "30px", alignItems: "center" }}>
        <div style={{ width: "100%", minHeight: "36px", boxSizing: "border-box", backgroundColor: colors.surface, borderBottom: `1px solid ${colors.border}`, display: "flex", alignItems: "center", justifyContent: "center" }}>
          <button onClick={() => setCollapsed(false)} title="Show monthly observations" aria-label="Show monthly observations" className="icon-btn" style={chevronBtn}><ChevronIcon dir="left" size={14} /></button>
        </div>
        <div style={{ display: "flex", flexDirection: "column", gap: "6px", paddingTop: "8px" }}>
          {counts.map((n, i) => {
            const tier = tierFor(n, i > lastMonth);
            return <div key={i} title={`${MONTH_FULL_NAMES[i]}: ${tier === "future" ? "-" : n}`} style={{ width: "10px", height: "10px", borderRadius: "2px", backgroundColor: tier === "future" ? colors.surface : statusColor(tier), border: tier === "future" ? `1px solid ${colors.border}` : "none", boxSizing: "border-box", outline: isThisYear && i === now.getMonth() ? `2px solid ${colors.primary}` : "none", outlineOffset: "1px" }} />;
          })}
        </div>
      </div>
    );
  }

  return (
    <div style={{ ...panel, width: "244px" }}>
      <style>{`
        @keyframes roam-pop { 0%, 60%, 100% { transform: scale(1); } 15% { transform: scale(1.45); } 30% { transform: scale(0.9); } }
        @keyframes roam-bounce { 0%, 50%, 100% { transform: translateY(0); } 15% { transform: translateY(-5px); } 30% { transform: translateY(0); } 40% { transform: translateY(-2px); } }
        @keyframes roam-swing { 0%, 60%, 100% { transform: rotate(0); } 15% { transform: rotate(18deg); } 30% { transform: rotate(-14deg); } 45% { transform: rotate(6deg); } }
        @keyframes roam-tada { 0%, 60%, 100% { transform: scale(1) rotate(0); } 10%, 20% { transform: scale(0.9) rotate(-6deg); } 30%, 50% { transform: scale(1.2) rotate(6deg); } 40% { transform: scale(1.2) rotate(-6deg); } }
        @keyframes roam-jelly { 0%, 60%, 100% { transform: scale(1, 1); } 15% { transform: scale(1.3, 0.8); } 30% { transform: scale(0.85, 1.2); } 45% { transform: scale(1.08, 0.95); } }
        @keyframes roam-heartbeat { 0%, 50%, 100% { transform: scale(1); } 10%, 30% { transform: scale(1.3); } 20% { transform: scale(1); } }
        @keyframes roam-wiggle { 0%, 60%, 100% { transform: rotate(0); } 10%, 30%, 50% { transform: rotate(-15deg); } 20%, 40% { transform: rotate(15deg); } }
        @keyframes roam-launch { 0%, 70%, 100% { transform: translate(0, 0); opacity: 1; } 30% { transform: translate(8px, -14px); opacity: 0; } 31% { transform: translate(-8px, 14px); opacity: 0; } 55% { transform: translate(0, 0); opacity: 1; } }
        @keyframes roam-starspin { 0% { transform: rotate(0); } 40%, 100% { transform: rotate(360deg); } }
        @keyframes roam-clap { 0%, 60%, 100% { transform: scale(1); } 10%, 30%, 50% { transform: scale(0.8); } 20%, 40% { transform: scale(1.15); } }
        @keyframes roam-float { 0%, 100% { transform: translateY(0) rotate(-4deg); } 50% { transform: translateY(-4px) rotate(4deg); } }
        @keyframes roam-flip { 0% { transform: rotateY(0); } 40%, 100% { transform: rotateY(360deg); } }
        @keyframes roam-fly { 0% { transform: translate(0, 0) scale(0.6); opacity: 1; } 100% { transform: translate(var(--dx), var(--dy)) scale(1.1); opacity: 0; } }
        @media (prefers-reduced-motion: reduce) { .roam-celebrate, .roam-burst { animation: none !important; } }
      `}</style>

      <div style={{ padding: "6px 10px", minHeight: "36px", boxSizing: "border-box", backgroundColor: colors.surface, borderBottom: `1px solid ${colors.border}`, fontWeight: "bold", fontSize: "13px", display: "flex", justifyContent: "space-between", alignItems: "center" }}>
        {showBoard ? (
          <span>Leaderboard</span>
        ) : live?.viewing ? (
          <span style={{ display: "flex", alignItems: "center", gap: "2px", minWidth: 0 }}>
            <span title={live.viewing.error || `Showing ${displayName(live.viewing.name)}'s observations`} style={{ minWidth: 0, whiteSpace: "nowrap", overflow: "hidden", textOverflow: "ellipsis" }}>{displayName(live.viewing.name)}</span>
            {!live.viewing.inCrew && (
              <button onClick={live.viewing.onAddToCrew} title="Add to my crew" aria-label={`Add ${displayName(live.viewing.name)} to my crew`} className="icon-btn" style={{ ...chevronBtn, width: "18px", height: "18px", flexShrink: 0, color: colors.primary }}><PlusIcon size={12} /></button>
            )}
            <button onClick={live.viewing.onClear} title="Back to your own observations" aria-label="Back to your own observations" className="icon-btn" style={{ ...chevronBtn, width: "18px", height: "18px", flexShrink: 0 }}><CloseIcon size={11} /></button>
          </span>
        ) : (
          <span>{year} Observations</span>
        )}
        <span style={{ display: "flex", alignItems: "center", gap: "2px", flexShrink: 0 }}>
          {board && (
            <button
              onClick={() => { const next = showBoard ? "months" : "board"; setView(next); if (next === "board") board.onOpen(); }}
              title={showBoard ? "Back to monthly observations" : "Leaderboard"}
              aria-label={showBoard ? "Back to monthly observations" : "Leaderboard"}
              aria-pressed={showBoard}
              className={showBoard ? undefined : "icon-btn"}
              style={{ ...chevronBtn, backgroundColor: showBoard ? colors.primary : "transparent", color: showBoard ? "#FFFFFF" : colors.text_muted }}
            >
              <TrophyIcon size={14} />
            </button>
          )}
          <button onClick={() => setCollapsed(true)} title="Hide monthly observations" aria-label="Hide monthly observations" className="icon-btn" style={chevronBtn}><ChevronIcon dir="right" size={14} /></button>
        </span>
      </div>

      {showBoard && board && (
        <LeaderboardView board={board} colors={colors} statusColor={statusColor} onPick={name => { setView("months"); board.onPick(name); }} />
      )}
      {!showBoard && <>

      <div style={{ padding: "6px 10px", borderBottom: `1px solid ${colors.border}`, fontSize: "11px", color: colors.text_muted, display: "flex", flexDirection: "column", gap: "2px" }}>
        {awaitingName && (
          <div style={{ color: live?.error && !live.loading ? STATUS.none : colors.debug_text, fontWeight: "bold" }}>
            {live?.viewing
              ? (live.viewing.loading ? "Updating..." : live.viewing.error ? "Could not load counts" : "No data")
              : !live?.observer ? (live?.loading ? "Finding your records..." : "Could not find your records")
              : live.loading ? "Updating..." : live.error ? "Could not load counts" : "Waiting for data"}
          </div>
        )}
        {!awaitingName && (
          <div>
            {isThisYear && <><span style={{ color: colors.text, fontWeight: "bold" }}>{MONTH_FULL_NAMES[now.getMonth()]}:</span> {thisMonthCount >= MONTHLY_TARGET ? `${thisMonthCount}, target met` : `${thisMonthCount} of ${MONTHLY_TARGET}`} · </>}
            {yearTotal} this year
          </div>
        )}
      </div>

      <div style={{ flex: 1, overflowY: "auto", padding: "6px 8px", display: "flex", flexDirection: "column", gap: "4px" }}>
        {counts.map((count, i) => {
          const tier = tierFor(count, i > lastMonth);
          const isCurrent = isThisYear && i === now.getMonth();
          const isCelebrate = tier === "celebrate";
          const celebration = CELEBRATIONS[i];
          const waiting = pending?.[i] ?? 0;
          const title = tier === "future"
            ? `${MONTH_FULL_NAMES[i]}: not started`
            : `${MONTH_FULL_NAMES[i]}: ${count} observation${count === 1 ? "" : "s"}${count >= MONTHLY_TARGET ? " (target met)" : ` (${MONTHLY_TARGET - count} short of ${MONTHLY_TARGET})`}`
              + (waiting ? `, plus ${waiting} submitted and waiting to be verified` : "");

          return (
            <div
              key={i}
              title={title}
              onClick={isCelebrate ? () => setBurstMonth(i) : undefined}
              style={{
                position: "relative", flexShrink: 0,
                display: "flex", flexDirection: "column", gap: "3px",
                padding: "2px 6px 2px 8px", borderRadius: "4px",
                border: `1px solid ${isCurrent ? colors.primary : colors.border}`,
                boxShadow: isCurrent ? `inset 0 0 0 1px ${colors.primary}` : "none",
                backgroundColor: colors.input_bg,
                cursor: isCelebrate ? "pointer" : "default",
              }}
            >
              <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: "6px" }}>
              <span style={{ fontSize: "13px", lineHeight: "16px", fontWeight: "bold", color: tier === "future" ? colors.text_muted : colors.text }}>{MONTH_NAMES[i]}</span>
              <span style={{ display: "flex", alignItems: "center", gap: "4px" }}>
                {isCelebrate && (
                  <span style={{ position: "relative", display: "inline-block", width: "16px", textAlign: "center", fontSize: "13px", lineHeight: 1 }}>
                    <span className="roam-celebrate" style={{ display: "inline-block", animation: `roam-${celebration.anim} ${celebration.anim === "float" ? "3s ease-in-out" : "2.6s ease-out"} infinite` }}>{celebration.emoji}</span>
                    {burstMonth === i && BURST.map(([dx, dy], p) => (
                      <span key={p} className="roam-burst" aria-hidden style={{ position: "absolute", left: 0, top: 0, pointerEvents: "none", ["--dx" as string]: `${dx}px`, ["--dy" as string]: `${dy}px`, animation: `roam-fly 0.9s ease-out ${p * 0.04}s both` }}>{celebration.emoji}</span>
                    ))}
                  </span>
                )}
                <span style={{
                  minWidth: "22px", padding: "1px 5px", boxSizing: "border-box", textAlign: "center", borderRadius: "4px",
                  fontSize: "11px", lineHeight: "14px", fontWeight: "bold", fontVariantNumeric: "tabular-nums",
                  backgroundColor: tier === "future" ? "transparent" : statusColor(tier),
                  color: tier === "future" ? colors.text_muted : "#FFFFFF",
                  border: tier === "future" ? `1px solid ${colors.border}` : `1px solid ${statusColor(tier)}`,
                }}>{tier === "future" ? "–" : count}</span>
                {waiting > 0 && (
                  <span style={{ fontSize: "11px", lineHeight: "14px", fontWeight: "bold", padding: "1px 4px", borderRadius: "4px", color: "#FFFFFF", backgroundColor: PENDING_BLUE }}>+{waiting}</span>
                )}
              </span>
              </div>
              {/* Target progress: one segment per observation toward MONTHLY_TARGET */}
              <div style={{ display: "flex", gap: "2px" }}>
                {Array.from({ length: MONTHLY_TARGET }, (_, d) => (
                  <div key={d} style={{ flex: 1, height: "3px", borderRadius: "1px",
                    backgroundColor: tier !== "future" && d < count ? statusColor(tier) : d < count + waiting ? PENDING_BLUE : colors.surface,
                    boxShadow: (tier !== "future" && d < count) || d < count + waiting ? "none" : `inset 0 0 0 1px ${colors.border}` }} />
                ))}
              </div>
            </div>
          );
        })}
      </div>

      <div style={{ padding: "4px 10px", borderTop: `1px solid ${colors.border}`, display: "flex", justifyContent: "space-between", fontSize: "11px", color: colors.text_muted }}>
        <Legend color={STATUS.none} label="0" />
        <Legend color={STATUS.partial} label="1–3" />
        <Legend color={STATUS.met} label={`${MONTHLY_TARGET}+`} />
      </div>

      </>}

      {live && (
        <div style={{ padding: "6px 6px 6px 8px", borderTop: `1px solid ${colors.border}`, display: "flex", alignItems: "center", gap: "4px" }}>
          <span
            title={live.observer ? `${displayName(live.observer)} (detected from your Microsoft sign-in)` : live.error || "Looking for your records"}
            style={{ flex: 1, minWidth: 0, fontSize: "11px", fontWeight: "bold", whiteSpace: "nowrap", overflow: "hidden", textOverflow: "ellipsis", color: live.observer ? colors.text : colors.text_muted }}
          >
            {live.observer ? displayName(live.observer) : live.loading ? "Finding you..." : "Not found"}
          </span>
          <button
            onClick={live.onRefresh}
            disabled={live.loading}
            title={live.loading ? "Updating..." : live.error ? `Could not refresh: ${live.error}` : `Updated ${live.updatedLabel} - click to refresh`}
            aria-label="Refresh observation counts"
            className="icon-btn"
            style={{ ...chevronBtn, flexShrink: 0, color: live.error && !live.loading ? STATUS.none : colors.text_muted, cursor: live.loading ? "wait" : "pointer" }}
          >
            <span style={{ display: "flex" }}>{live.loading ? <SpinnerIcon size={13} /> : <RefreshIcon size={13} />}</span>
          </button>
        </div>
      )}
      {live && (
        <div style={{ padding: "0 6px 6px 8px", display: "flex", gap: "4px" }}>
          <button
            onClick={live.onLookup}
            title="See another person's observation counts"
            style={{ flex: 1, minWidth: 0, display: "flex", alignItems: "center", gap: "5px", padding: "3px 6px", border: `1px solid ${colors.border}`, borderRadius: "4px", backgroundColor: colors.input_bg, color: colors.text_muted, fontFamily: "inherit", fontSize: "11px", cursor: "text", textAlign: "left" }}
          >
            <SearchIcon size={12} />
            <span>Look up a colleague</span>
          </button>
          <button
            onClick={live.onOpenCrew}
            title={live.crewSize ? `My crew (${live.crewSize})` : "My crew: add colleagues to compete with"}
            aria-label="My crew"
            className="icon-btn"
            style={{ flexShrink: 0, display: "flex", alignItems: "center", gap: "3px", padding: "3px 6px", border: `1px solid ${colors.border}`, borderRadius: "4px", backgroundColor: colors.input_bg, color: colors.text, fontFamily: "inherit", fontSize: "11px", fontWeight: "bold", cursor: "pointer" }}
          >
            <UsersIcon size={13} />
            {live.crewSize > 0 && <span style={{ fontVariantNumeric: "tabular-nums" }}>{live.crewSize}</span>}
          </button>
        </div>
      )}
      {onShuffle && (
        <div style={{ padding: "6px 8px", backgroundColor: colors.debug_bg, borderTop: `1px solid ${colors.debug_border}`, display: "flex", justifyContent: "space-between", alignItems: "center", gap: "4px" }}>
          <span style={{ fontSize: "11px", fontWeight: "bold", color: colors.debug_text }}>SAMPLE DATA</span>
          <button onClick={onShuffle} style={{ ...smallBtn, backgroundColor: colors.card_bg, borderColor: colors.debug_text, color: colors.debug_text }}>Shuffle</button>
        </div>
      )}
    </div>
  );
}

function Legend({ color, label }: { color: string; label: string }) {
  return (
    <span style={{ display: "flex", alignItems: "center", gap: "3px" }}>
      <span style={{ width: "8px", height: "8px", borderRadius: "2px", backgroundColor: color }} />{label}
    </span>
  );
}

/** Top 10 of the user's location or discipline this month, plus their own position. */
function LeaderboardView({ board, colors, statusColor, onPick }: {
  board: NonNullable<MonthlySidebarProps["board"]>;
  colors: SidebarColors;
  statusColor: (tier: MonthTier) => string;
  onPick: (name: string) => void;
}) {
  const footerBtn = { display: "flex", alignItems: "center", gap: "4px", padding: "2px 6px", border: `1px solid ${colors.border}`, borderRadius: "4px", backgroundColor: colors.input_bg, color: colors.text, fontFamily: "inherit", fontSize: "11px", fontWeight: "bold" as const, cursor: "pointer" };
  const iconBtn = { width: "20px", height: "20px", padding: 0, border: "none", borderRadius: "4px", background: "none", color: colors.text_muted, cursor: "pointer", display: "flex", alignItems: "center", justifyContent: "center", flexShrink: 0 };
  const row = (r: RankRow, pinned = false) => {
    const tier = tierFor(r.count, false);
    const nudge = board.nudge?.(r) ?? null;
    const line = (
      <button
        key={(pinned ? "me-" : "") + r.name}
        onClick={() => onPick(r.name)}
        title={`${displayName(r.name)}: ${r.count} this month - click to see their months`}
        className="icon-btn"
        style={{ display: "flex", alignItems: "center", gap: "6px", width: "100%", minWidth: 0, padding: "4px 6px", border: `1px solid ${r.isMe ? colors.primary : colors.border}`, boxShadow: r.isMe ? `inset 0 0 0 1px ${colors.primary}` : "none", borderRadius: "4px", backgroundColor: colors.input_bg, color: colors.text, fontFamily: "inherit", textAlign: "left", cursor: "pointer" }}
      >
        <span style={{ width: "22px", flexShrink: 0, fontSize: "11px", fontWeight: "bold", color: colors.text_muted, fontVariantNumeric: "tabular-nums" }}>#{r.rank}</span>
        <span style={{ flex: 1, minWidth: 0, fontSize: "13px", fontWeight: r.isMe ? "bold" : 600, whiteSpace: "nowrap", overflow: "hidden", textOverflow: "ellipsis" }}>{r.isMe ? "You" : displayName(r.name)}</span>
        {r.count >= 10 && <span aria-hidden style={{ fontSize: "12px" }}>🏆</span>}
        <span style={{ minWidth: "22px", padding: "1px 5px", boxSizing: "border-box", textAlign: "center", borderRadius: "4px", fontSize: "11px", lineHeight: "14px", fontWeight: "bold", fontVariantNumeric: "tabular-nums", color: "#FFFFFF", backgroundColor: statusColor(tier) }}>{r.count}</span>
      </button>
    );
    if (!nudge) return line;
    const sent = nudge === "sent";
    return (
      <div key={"n-" + r.name} style={{ display: "flex", alignItems: "center", gap: "3px" }}>
        {line}
        <button
          onClick={() => board.onNudge?.(r)}
          disabled={sent}
          title={sent ? "Nudged recently" : `Nudge ${displayName(r.name)} on Teams: ${MONTHLY_TARGET - r.count} more to reach ${MONTHLY_TARGET}`}
          aria-label={sent ? `${displayName(r.name)} was nudged recently` : `Nudge ${displayName(r.name)} on Teams`}
          className={sent ? undefined : "icon-btn"}
          style={{ ...iconBtn, width: "26px", height: "26px", border: `1px solid ${sent ? colors.border : colors.primary}`, backgroundColor: sent ? "transparent" : colors.input_bg, color: sent ? colors.text_muted : colors.primary, cursor: sent ? "default" : "pointer" }}
        >
          {sent ? <CheckIcon size={12} /> : <NudgeIcon size={13} />}
        </button>
      </div>
    );
  };
  // Re-check the age every minute while the board is open.
  const [, tick] = useState(0);
  useEffect(() => { const t = window.setInterval(() => tick(n => n + 1), 60000); return () => window.clearInterval(t); }, []);
  const ageHours = board.updatedAt ? (Date.now() - new Date(board.updatedAt).getTime()) / 3600000 : Infinity;
  const stale = !board.loading && !board.waitingFor && ageHours > STALE_HOURS;
  const when = board.updatedAt
    ? new Date(board.updatedAt).toLocaleString("en-GB", { weekday: "short", day: "numeric", month: "short", hour: "2-digit", minute: "2-digit" })
    : "";
  return (
    <div style={{ flex: 1, minHeight: 0, display: "flex", flexDirection: "column" }}>
      <div style={{ padding: "6px 8px", borderBottom: `1px solid ${colors.border}`, display: "flex", flexDirection: "column", gap: "4px" }}>
        <select
          value={board.scope}
          onChange={e => board.onScope(e.target.value)}
          aria-label="Leaderboard group"
          style={{ width: "100%", padding: "3px 5px", fontSize: "11px", fontWeight: "bold", fontFamily: "inherit", border: `1px solid ${colors.border}`, borderRadius: "4px", backgroundColor: colors.input_bg, color: colors.text }}
        >
          {board.options.map(o => <option key={o.value} value={o.value}>{o.label}</option>)}
        </select>
        <div style={{ display: "flex", alignItems: "center", gap: "4px", fontSize: "11px", color: colors.text_muted }}>
          <span style={{ flex: 1, minWidth: 0 }}>
            {board.total > 0 ? <><b style={{ color: colors.text }}>{board.monthLabel}:</b> {board.onTarget} of {board.total} on target</> : board.monthLabel}
          </span>
          <button
            onClick={board.onRefresh}
            disabled={board.loading || !!board.waitingFor}
            title={board.loading ? "Updating..." : board.waitingFor ? `Waiting for ${board.waitingFor}` : board.error ? `Could not refresh: ${board.error}` : stale ? `Out of date (updated ${board.updatedLabel}) - click to refresh` : `Updated ${board.updatedLabel} - click to refresh`}
            aria-label="Refresh leaderboard"
            className={stale ? undefined : "icon-btn"}
            style={stale
              ? { ...iconBtn, width: "auto", padding: "0 6px", gap: "3px", border: `1px solid ${STATUS.none}`, borderRadius: "4px", backgroundColor: STATUS.none, color: "#FFFFFF", fontSize: "11px", fontWeight: "bold", cursor: "pointer" }
              : { ...iconBtn, color: board.error && !board.loading ? STATUS.none : colors.text_muted, cursor: board.loading ? "wait" : "pointer" }}
          >
            {board.loading ? <SpinnerIcon size={13} /> : <RefreshIcon size={13} />}{stale && !board.loading && "Refresh"}
          </button>
        </div>
        {!board.waitingFor && (
          <div aria-label="Leaderboard data age" role={stale ? "alert" : undefined}
            style={{ fontSize: "10.5px", lineHeight: 1.35, color: stale ? STATUS.none : colors.text_muted, fontWeight: stale ? "bold" : "normal" }}>
            {board.loading ? "Updating..."
              : !board.updatedAt ? "Not loaded yet: press refresh."
              : stale ? `Out of date: last updated ${board.updatedLabel} (${when}). Press Refresh.`
              : `Updated ${board.updatedLabel} (${when})`}
          </div>
        )}
      </div>

      <div style={{ flex: 1, minHeight: 0, overflowY: "auto", padding: "6px 8px", display: "flex", flexDirection: "column", gap: "3px" }}>
        {board.top.length === 0 ? (
          <div style={{ padding: "12px 4px", fontSize: "13px", color: board.error ? STATUS.none : colors.text_muted, display: "flex", alignItems: "center", gap: "6px" }}>
            {board.loading ? <><SpinnerIcon size={14} /> Loading the leaderboard...</>
              : board.waitingFor ? <><SpinnerIcon size={14} /> <span>Waiting for {board.waitingFor}. It arrives with your own counts.</span></>
              : board.error ? "Could not load the leaderboard." : "No leaderboard yet."}
          </div>
        ) : (
          board.top.map(r => row(r))
        )}
      </div>

      {(board.crewHint || board.onManageCrew || board.note) && (
        <div style={{ padding: "6px 8px", borderTop: `1px solid ${colors.border}`, display: "flex", flexDirection: "column", gap: "4px", fontSize: "11px", color: colors.text_muted }}>
          {board.crewHint && <span>Add colleagues with <b>+</b> in "Look up a colleague", or paste a list.</span>}
          {board.note && <span>{board.note}</span>}
          {board.onAskJoin && (
            <button onClick={board.onAskJoin} style={{ ...footerBtn, alignSelf: "flex-start", backgroundColor: colors.primary, borderColor: colors.primary, color: "#FFFFFF" }}>Ask to join</button>
          )}
          {board.nudge && board.top.some(r => board.nudge!(r) === "ready") && <span>Below {MONTHLY_TARGET}? Nudge them on Teams with the message button.</span>}
          {board.onManageCrew && (
            <div style={{ display: "flex", gap: "4px", flexWrap: "wrap" }}>
              <button onClick={board.onManageCrew} style={footerBtn}>
                <UsersIcon size={12} /> {board.manageLabel ?? "Manage crew"}
              </button>
              {board.onCopyCrew && (
                <button onClick={board.onCopyCrew} title="Copy your crew's names to share with others" style={footerBtn}>
                  <CopyIcon size={12} /> Share
                </button>
              )}
              {board.onExportCrew && (
                <button onClick={board.onExportCrew} title="Export this year's counts to Excel" aria-label="Export to Excel" style={footerBtn}>
                  <DownloadIcon size={12} /> Excel
                </button>
              )}
            </div>
          )}
        </div>
      )}
      {board.me && (
        <div style={{ padding: "6px 8px", borderTop: `1px solid ${colors.border}`, display: "flex", flexDirection: "column", gap: "3px" }}>
          <div style={{ fontSize: "11px", color: colors.text_muted }}>Your position: <b style={{ color: colors.text }}>#{board.me.rank} of {board.total}</b></div>
          {!board.top.some(r => r.isMe) && row(board.me, true)}
        </div>
      )}
      {!board.complete && board.total > 0 && (
        <div style={{ padding: "4px 8px", fontSize: "11px", color: colors.debug_text, backgroundColor: colors.debug_bg }}>Only part of this group was available, so the ranking may be incomplete.</div>
      )}
    </div>
  );
}
