import { memo, useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { PointerEvent as ReactPointerEvent } from "react";
import { Menu } from "@tauri-apps/api/menu";
import { writeText } from "@tauri-apps/plugin-clipboard-manager";
import { cellText, detailsJson, shouldCopyCell } from "./cellCopy";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { tabLabels } from "./tabLabels";
import { ResultTable } from "./ResultTable";
import { CellDialog, type CellDialogHandle } from "./CellDialog";
import type { Connection, FkTarget, ResultSet, Selection, Table } from "./types";
import { TableList } from "./TableList";
import { BottomPanel } from "./BottomPanel";
import { ReviewDialog, type Review, type ReviewDialogHandle } from "./ReviewDialog";
import { DEFAULT_LIMIT, quoteIdent, quoteLiteral, titleFromSql } from "./sql";

type Tab = {
  id: number;
  title: string;
  /** Title is a table name (vs "New tab"). */
  fromTable: boolean;
  /** Start time (ms) of the most recent query. */
  lastRunAt: number | null;
  /** SQL of the most recent run (the bottom panel's Info describes its tables). */
  lastSql: string | null;
  /** Where this tab's queries run; independent of the sidebar and of other tabs. */
  target: Selection | null;
  sql: string;
  results: ResultSet[];
  error: string;
  busy: boolean;
  elapsed: number | null;
  /** Run that produced `results`. */
  resultsRun: number;
  /** SQL and start time of the run whose `results` are shown (lastSql/lastRunAt move on at the next run's start). */
  resultsSql: string | null;
  resultsAt: number | null;
  /** FK target per result column, from the run it describes; arrives independently of results. */
  fks: { run: number; cols: (FkTarget | null)[] } | null;
};


let nextTabId = 1;
const makeTab = (target: Selection | null, table?: string, sql = ""): Tab => ({
  id: nextTabId++,
  title: table ?? "New tab",
  fromTable: table !== undefined,
  lastRunAt: null,
  lastSql: null,
  target,
  sql,
  results: [],
  error: "",
  busy: false,
  elapsed: null,
  resultsRun: 0,
  resultsSql: null,
  resultsAt: null,
  fks: null,
});

/** Backend error (prefix) for a connection with `confirm` that wasn't confirmed, or whose tunnel closed. */
const NEEDS_CONFIRM = "Not connected: this connection starts only when you press Connect.";

export default function App() {
  const [connections, setConnections] = useState<Connection[]>([]);
  // Sidebar browsing state. Connection and database change together, so switching
  // connections resets to its configured dbname in one step without a fetch against the old db.
  const [sel, setSel] = useState<Selection | null>(null);
  const [databases, setDatabases] = useState<string[]>([]);
  const [tables, setTables] = useState<Table[]>([]);
  const [sidebarError, setSidebarError] = useState("");
  const [loadingTables, setLoadingTables] = useState(false);
  // Lines the selected connection's tunnel_command / password_command print while it connects
  // (streamed by the backend); cleared when its tables load.
  const [connectOutput, setConnectOutput] = useState<string[]>([]);
  const selConnRef = useRef<string | undefined>(undefined);
  selConnRef.current = sel?.conn;
  useEffect(() => {
    const unlisten = listen<{ connection: string; line: string }>("connect-output", (e) => {
      if (e.payload.connection === selConnRef.current) setConnectOutput((o) => [...o.slice(-499), e.payload.line]);
    });
    return () => {
      unlisten.then((f) => f());
    };
  }, []);
  const connectOutputRef = useRef<HTMLPreElement>(null);
  useEffect(() => {
    const el = connectOutputRef.current;
    if (el) el.scrollTop = el.scrollHeight;
  }, [connectOutput]);
  // Connections with `confirm` that the user pressed Connect on (mirrors the backend; cleared by
  // Reconnect, and per connection when the backend says it needs Connect again).
  const [confirmed, setConfirmed] = useState<ReadonlySet<string>>(new Set());
  const unconfirm = useCallback((conn: string, e: unknown) => {
    if (String(e).startsWith(NEEDS_CONFIRM))
      setConfirmed((s) => {
        const next = new Set(s);
        next.delete(conn);
        return next;
      });
  }, []);
  const [tabs, setTabs] = useState<Tab[]>(() => [makeTab(null)]);
  const [activeId, setActiveId] = useState(() => tabs[0].id);
  // Latest run per tab; only that run may write results, so a slow earlier
  // query can't overwrite a newer one.
  const runIds = useRef(new Map<number, number>());
  const appRef = useRef<HTMLDivElement>(null);
  const cellDialog = useRef<CellDialogHandle>(null);
  const inspect = useCallback((value: string) => cellDialog.current?.open(value), []);
  const reviewDialog = useRef<ReviewDialogHandle>(null);
  const review = useCallback((r: Review) => reviewDialog.current?.open(r), []);

  const updateTab = useCallback((id: number, patch: Partial<Tab>) => {
    setTabs((ts) => ts.map((t) => (t.id === id ? { ...t, ...patch } : t)));
  }, []);

  // Bumped by the reconnect button to re-fetch the sidebar's databases and tables.
  const [epoch, setEpoch] = useState(0);

  const loadConnections = useCallback(
    () =>
      invoke<Connection[]>("list_connections")
        .then((list) => {
          setConnections(list);
          if (list.length) {
            const first = { conn: list[0].name, db: list[0].dbname };
            // Keep the current selection unless its connection is gone from the config.
            setSel((cur) => (cur && list.some((c) => c.name === cur.conn) ? cur : first));
            setTabs((ts) => ts.map((t) => (t.target ? t : { ...t, target: first })));
          }
        })
        .catch((e) => setSidebarError(String(e))),
    [],
  );
  useEffect(() => {
    loadConnections();
  }, [loadConnections]);

  // Drops every backend connection (queries stuck on a dead one fail right away), re-reads the
  // config and reloads the sidebar. Tabs keep their SQL and results; their next run reconnects.
  const reconnect = useCallback(() => {
    setConfirmed(new Set());
    invoke("reset_connections")
      .catch(() => {})
      .then(loadConnections)
      .then(() => setEpoch((n) => n + 1));
  }, [loadConnections]);

  const selConn = connections.find((c) => c.name === sel?.conn);
  // A connection with `confirm` loads nothing until Connect is pressed.
  const awaitingConnect = !!selConn?.confirm && !confirmed.has(selConn.name);
  const connect = () => {
    if (!selConn) return;
    const name = selConn.name;
    setSidebarError("");
    invoke("confirm_connection", { connection: name }).then(() => setConfirmed((s) => new Set(s).add(name)));
  };

  // The database list is server-wide, so it only depends on the connection.
  const defaultDb = selConn?.dbname;
  useEffect(() => {
    setDatabases([]);
    if (!sel || !defaultDb || awaitingConnect) return;
    let stale = false;
    invoke<string[]>("list_databases", { connection: sel.conn, database: defaultDb })
      .then((dbs) => !stale && setDatabases(dbs))
      .catch(() => {});
    return () => {
      stale = true;
    };
  }, [sel?.conn, defaultDb, epoch, awaitingConnect]);

  useEffect(() => {
    setTables([]);
    // Keeps the error that sent us back to Connect (e.g. the tunnel's output).
    if (!sel || awaitingConnect) return;
    let stale = false;
    setSidebarError("");
    setConnectOutput([]);
    setLoadingTables(true);
    invoke<Table[]>("list_tables", { connection: sel.conn, database: sel.db })
      .then((t) => {
        if (stale) return;
        setConnectOutput([]);
        setTables(t);
      })
      .catch((e) => {
        if (stale) return;
        setSidebarError(String(e));
        unconfirm(sel.conn, e);
      })
      .finally(() => !stale && setLoadingTables(false));
    return () => {
      stale = true;
    };
  }, [sel?.conn, sel?.db, epoch, awaitingConnect, unconfirm]);

  const run = useCallback(
    async (tabId: number, on: Selection | null, query: string) => {
      if (!on || !query.trim()) return;
      const id = (runIds.current.get(tabId) ?? 0) + 1;
      runIds.current.set(tabId, id);
      const startedAt = Date.now();
      // The title follows whatever runs, so hand-typed SQL renames the tab too.
      updateTab(tabId, { busy: true, error: "", lastRunAt: startedAt, lastSql: query, ...titleFromSql(query) });
      // Fired alongside the query (not awaited): the backend pipelines both on one
      // connection, and results render without waiting for FK info.
      invoke<(FkTarget | null)[] | null>("describe_columns", { connection: on.conn, database: on.db, sql: query })
        .then((cols) => runIds.current.get(tabId) === id && updateTab(tabId, { fks: cols ? { run: id, cols } : null }))
        .catch(() => {});
      const start = performance.now();
      let res: ResultSet[] = [];
      let err = "";
      try {
        res = await invoke<ResultSet[]>("run_query", { connection: on.conn, database: on.db, sql: query });
      } catch (e) {
        err = String(e);
        unconfirm(on.conn, e);
      }
      if (runIds.current.get(tabId) !== id) return;
      updateTab(tabId, {
        results: res,
        resultsRun: id,
        resultsSql: query,
        resultsAt: startedAt,
        error: err,
        elapsed: Math.round(performance.now() - start),
        busy: false,
      });
    },
    [updateTab, unconfirm],
  );

  /** Open a new tab titled `table` on `on`, running `sql`. */
  const openQueryTab = useCallback(
    (on: Selection, table: string, sql: string) => {
      const tab = makeTab(on, table, sql);
      setTabs((ts) => [...ts, tab]);
      setActiveId(tab.id);
      run(tab.id, on, sql);
    },
    [run],
  );

  const openFk = useCallback(
    (on: Selection, fk: FkTarget, value: string) =>
      openQueryTab(
        on,
        fk.table,
        `SELECT * FROM ${quoteIdent(fk.schema)}.${quoteIdent(fk.table)} WHERE ${quoteIdent(fk.column)} = ${quoteLiteral(value)} LIMIT ${DEFAULT_LIMIT}`,
      ),
    [openQueryTab],
  );

  // Labels depend only on these fields, so recompute when they change — not on every keystroke or result.
  const labelKey = tabs
    .map((t) => [t.id, t.title, t.fromTable, t.target?.conn, t.target?.db, t.lastRunAt].join("\u0000"))
    .join("\u0001");
  const labels = useMemo(
    () =>
      tabLabels(
        tabs.map((t) => ({
          id: t.id,
          title: t.title,
          fromTable: t.fromTable,
          conn: t.target?.conn ?? "",
          db: t.target?.db ?? "",
          lastRunAt: t.lastRunAt,
        })),
      ),
    [labelKey],
  );

  const setSql = useCallback((id: number, sql: string) => updateTab(id, { sql }), [updateTab]);

  function openTable(t: Table, inNewTab: boolean) {
    if (!sel) return;
    const q = `SELECT * FROM ${quoteIdent(t.schema)}.${quoteIdent(t.name)} LIMIT ${DEFAULT_LIMIT}`;
    let tabId = activeId;
    if (inNewTab) {
      const tab = makeTab(sel, t.name, q);
      tabId = tab.id;
      setTabs((ts) => [...ts, tab]);
    } else {
      updateTab(tabId, { target: sel, title: t.name, fromTable: true, sql: q });
    }
    setActiveId(tabId);
    run(tabId, sel, q);
  }

  // Writes the sidebar width straight to a CSS variable on .app: no React state, so a
  // drag re-renders neither pane (the browser just re-lays out).
  function startPaneDrag(e: ReactPointerEvent<HTMLDivElement>) {
    if (e.button !== 0) return;
    e.preventDefault();
    const app = appRef.current!;
    const startX = e.clientX;
    const startW = app.querySelector(".sidebar")!.getBoundingClientRect().width;
    const prevCursor = document.body.style.cursor;
    document.body.style.cursor = "col-resize";
    const move = (ev: PointerEvent) => {
      const w = Math.min(Math.max(startW + ev.clientX - startX, 120), window.innerWidth - 200);
      app.style.setProperty("--sidebar-w", `${w}px`);
    };
    const up = () => {
      document.body.style.cursor = prevCursor;
      window.removeEventListener("pointermove", move);
      window.removeEventListener("pointerup", up);
    };
    window.addEventListener("pointermove", move);
    window.addEventListener("pointerup", up);
  }

  function newTab() {
    const tab = makeTab(sel);
    setTabs((ts) => [...ts, tab]);
    setActiveId(tab.id);
  }

  function closeTab(id: number) {
    runIds.current.delete(id);
    const i = tabs.findIndex((t) => t.id === id);
    let rest = tabs.filter((t) => t.id !== id);
    if (!rest.length) rest = [makeTab(sel)];
    setTabs(rest);
    if (id === activeId) setActiveId(rest[Math.min(i, rest.length - 1)].id);
  }

  return (
    <div className="app" ref={appRef}>
      <aside className="sidebar">
        <div className="conn-row">
          <select
            value={sel?.conn ?? ""}
            onChange={(e) => {
              const c = connections.find((c) => c.name === e.target.value);
              if (c) {
                setSidebarError("");
                setSel({ conn: c.name, db: c.dbname });
              }
            }}
          >
            {connections.length === 0 && <option value="">No connections</option>}
            {connections.map((c) => (
              <option key={c.name} value={c.name}>
                {c.name}
              </option>
            ))}
          </select>
          <button title="Reconnect: drop all database connections and reload (use after a network change)" onClick={reconnect}>
            ⟳
          </button>
        </div>
        {sel && (
          <select value={sel.db} onChange={(e) => setSel({ ...sel, db: e.target.value })}>
            {/* Keep the selected db listed even if listing databases failed. */}
            {(databases.includes(sel.db) ? databases : [sel.db, ...databases]).map((d) => (
              <option key={d} value={d}>
                {d}
              </option>
            ))}
          </select>
        )}
        {awaitingConnect && (
          <div className="confirm-panel">
            <p>{selConn?.confirm}</p>
            <button onClick={connect}>Connect</button>
          </div>
        )}
        {loadingTables && !awaitingConnect && <p className="connecting">Connecting…</p>}
        {/* Stays after a failure, next to the error. */}
        {connectOutput.length > 0 && !awaitingConnect && (
          <pre className="connect-output" ref={connectOutputRef}>
            {connectOutput.join("\n")}
          </pre>
        )}
        {sidebarError && <pre className="error">{sidebarError}</pre>}
        {/* Keyed by selection so folders start collapsed on every connection/database change. */}
        <TableList key={sel ? `${sel.conn}\u0000${sel.db}` : ""} tables={tables} onOpen={openTable} />
      </aside>
      <div className="divider" onPointerDown={startPaneDrag} />
      <main className="main">
        <div className="tabbar">
          {tabs.map((t) => (
            <div
              key={t.id}
              className={t.id === activeId ? "tab active" : "tab"}
              title={t.target ? `${t.target.conn} / ${t.target.db}` : undefined}
              onClick={() => setActiveId(t.id)}
            >
              <span className="tab-title">{labels.get(t.id)}</span>
              <button
                className="tab-close"
                title="Close tab"
                onClick={(e) => {
                  e.stopPropagation();
                  closeTab(t.id);
                }}
              >
                ×
              </button>
            </div>
          ))}
          <button className="tab-new" title="New tab" onClick={newTab}>
            +
          </button>
        </div>
        {/* Background tabs stay mounted (hidden) so switching is instant and keeps scroll position. */}
        {tabs.map((t) => (
          <TabPane key={t.id} tab={t} active={t.id === activeId} onSqlChange={setSql} onRun={run} onOpenFk={openFk} onInspect={inspect} onOpenTab={openQueryTab}
            connection={connections.find((c) => c.name === t.target?.conn)} onReview={review} />
        ))}
      </main>
      <CellDialog ref={cellDialog} />
      <ReviewDialog ref={reviewDialog} />
    </div>
  );
}

type TabPaneProps = {
  tab: Tab;
  active: boolean;
  onSqlChange: (id: number, sql: string) => void;
  onRun: (id: number, on: Selection | null, sql: string) => void;
  onOpenFk: (on: Selection, fk: FkTarget, value: string) => void;
  onInspect: (value: string) => void;
  connection: Connection | undefined;
  onReview: (review: Review) => void;
  onOpenTab: (on: Selection, table: string, sql: string) => void;
};

// Memoized so typing in or running one tab doesn't re-render other tabs' result tables.
const TabPane = memo(function TabPane({ tab, active, onSqlChange, onRun, onOpenFk, onInspect, connection, onReview, onOpenTab }: TabPaneProps) {
  const { target, results, error, busy, elapsed } = tab;
  // Only trust FK info describing the run whose results are shown; describe works on single statements.
  const colFks = tab.fks && tab.fks.run === tab.resultsRun && results.length === 1 ? tab.fks.cols : null;
  const sqlRef = useRef<HTMLTextAreaElement>(null);
  // Selected cell of the shown results, kept in a ref (selecting re-renders nothing) and tagged with
  // the run it came from so a re-query invalidates it. Read by the edit panel's row shortcuts.
  const selection = useRef<{ run: number; values: (string | null)[]; col: number; columns: string[] } | null>(null);
  const resultsRun = useRef(tab.resultsRun);
  resultsRun.current = tab.resultsRun;
  // data-has-sel on the pane lets CSS un-grey selection-dependent controls (relation arrows)
  // without re-rendering; cleared when a new run replaces the results.
  const paneRef = useRef<HTMLDivElement>(null);
  const onSelect = useCallback((s: { values: (string | null)[]; col: number; columns: string[] }) => {
    selection.current = { run: resultsRun.current, ...s };
    if (paneRef.current) paneRef.current.dataset.hasSel = "";
  }, []);
  useEffect(() => {
    if (paneRef.current) delete paneRef.current.dataset.hasSel;
  }, [tab.resultsRun]);
  const getSelection = useCallback(() => {
    const s = selection.current;
    return s && s.run === resultsRun.current ? s : null;
  }, []);

  // Copy cell / copy details. Read the latest tab through a ref so the callbacks stay stable.
  const tabRef = useRef(tab);
  tabRef.current = tab;
  const copyCell = useCallback(() => {
    const s = getSelection();
    if (s) writeText(cellText(s.values[s.col])).catch(() => {});
  }, [getSelection]);
  const copyDetails = useCallback(() => {
    const s = getSelection();
    const t = tabRef.current;
    if (!s || !t.target || t.resultsSql === null || t.resultsAt === null) return;
    const json = detailsJson({
      columns: s.columns,
      row: s.values,
      col: s.col,
      sql: t.resultsSql,
      ranAt: t.resultsAt,
      connection: t.target.conn,
      database: t.target.db,
    });
    writeText(json).catch(() => {});
  }, [getSelection]);
  // Native context menu (clipboard goes through the plugin: a menu click isn't a page user gesture).
  const onCellMenu = useCallback(() => {
    Menu.new({
      items: [
        { id: "copy-cell", text: "Copy cell", accelerator: "CmdOrCtrl+C", action: copyCell },
        { id: "copy-details", text: "Copy details", accelerator: "CmdOrCtrl+Shift+C", action: copyDetails },
      ],
    })
      .then((menu) => menu.popup())
      .catch(() => {});
  }, [copyCell, copyDetails]);
  // ⌘C / ⌘⇧C on the selected cell, only for the visible tab, and never instead of a normal copy
  // (text selected, typing in a field, or a dialog open).
  useEffect(() => {
    if (!active) return;
    const onKey = (e: KeyboardEvent) => {
      if (!(e.metaKey || e.ctrlKey) || e.altKey || e.key.toLowerCase() !== "c") return;
      if (!getSelection() || !shouldCopyCell(document)) return;
      e.preventDefault();
      if (e.shiftKey) copyDetails();
      else copyCell();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [active, getSelection, copyCell, copyDetails]);
  // The last run's rows are on screen (one result set with columns). The edit panel only asks
  // the backend about the query after this, so it never delays showing the table.
  const rowsShown = !busy && !error && tab.resultsRun > 0 && results.length === 1 && results[0].columns.length > 0;
  // Option-click insert: only while this tab's SQL box has focus. Returns whether it inserted,
  // so the caller knows to cancel the mousedown (which keeps focus and the cursor here).
  const insertSql = useCallback(
    (text: string) => {
      const ta = sqlRef.current;
      if (!ta || document.activeElement !== ta) return false;
      // insertText keeps native undo and fires input -> onChange; fallback if unsupported.
      if (!document.execCommand("insertText", false, text)) {
        ta.setRangeText(text, ta.selectionStart, ta.selectionEnd, "end");
        onSqlChange(tab.id, ta.value);
      }
      return true;
    },
    [tab.id, onSqlChange],
  );
  return (
    <div className="pane" hidden={!active} ref={paneRef}>
      <textarea
        ref={sqlRef}
        className="sql"
        rows={1}
        value={tab.sql}
        placeholder="SQL — Enter to run, Shift+Enter for newline"
        spellCheck={false}
        onChange={(e) => onSqlChange(tab.id, e.target.value)}
        onKeyDown={(e) => {
          if (e.key === "Enter" && !e.shiftKey) {
            e.preventDefault();
            onRun(tab.id, target, tab.sql);
          }
        }}
      />
      <div className="status">
        <span>{target ? `${target.conn} / ${target.db}` : ""}</span>
        <span>{busy ? "Running…" : elapsed !== null && !error ? `${elapsed} ms` : ""}</span>
      </div>
      <div className="results">
        {error && <pre className="error">{error}</pre>}
        {results.map((r, i) =>
          r.columns.length ? (
            // Keyed by run so a re-query starts with fresh (auto) column widths.
            <ResultTable key={`${tab.resultsRun}-${i}`} result={r} fks={colFks} target={target} onOpenFk={onOpenFk} onInspect={onInspect} onInsert={insertSql} onSelect={onSelect} onCellMenu={onCellMenu} />
          ) : (
            <div key={i} className="affected">
              {r.affected} row(s) affected
            </div>
          ),
        )}
      </div>
      <BottomPanel
        active={active}
        target={target}
        lastSql={tab.lastSql}
        connection={connection}
        onReview={onReview}
        rowsShown={rowsShown}
        getSelection={getSelection}
        onOpenTab={onOpenTab}
      />
    </div>
  );
});
