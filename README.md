# jerrys-db-viewer

A deliberately tiny Postgres viewer: Tauri 2 + React + tokio-postgres.

- Pick a connection, then a database (defaults to the configured `dbname`), see its tables
  (`public` tables flat; every other schema is a collapsed folder, click to expand).
  Double-click a table to `SELECT * … LIMIT 420` in the current tab, ⌘-click to open it in a new tab.
- Tabs (`+` / `×`) each keep their own connection, database, SQL and results.
- Drag a column header's right edge to resize it; double-click the header to shrink it to ~3 characters,
  double-click its right edge to restore the default width. Widths reset on re-query.
- Each tab has a bottom panel (drag its top edge to resize; click the open tab to collapse):
  - **relations**: for a query reading a single table, its FK parents (tables it references) and children
    (tables referencing it), with ON DELETE actions. With a cell selected, click a → / ← arrow to open the
    linked parent/child rows of that row in a new tab.
  - **info**: metadata for every table the tab's last query touches (found via `EXPLAIN`, so nothing runs).
  - **edit**: write SQL, **review** shows exactly what will run and on which connection/database, **execute** runs it.
    When the tab's last query reads exactly one table (WHERE / ORDER BY / LIMIT / column lists are fine; no joins),
    shortcuts generate SQL for the
    selected cell: **delete row** / **edit value** / **edit row** (by primary key or unique index; edit row prefills
    every editable column) and **add row** (defaults/NULLs). Generated rows annotate each value with its column and type.
- With a cell selected, ⌘C copies its value and ⌘⇧C copies JSON details (field, row, query, query time,
  connection, database); both are also in the cell's right-click menu. ⌘C still copies selected text normally.
- Click a cell to select it (its row and column get a lighter tint; colors follow the system selection color).
- With the SQL box focused, ⌥-click a header to insert `"column"`, or a cell to insert `'value'` (or `NULL`), at the cursor.
- Press and hold a cell for 500ms to open its full value in a dialog (copy / close).
- Foreign-key values are underlined; ⌘-click one to open the referenced row(s) in a new tab.
  FKs are cached per database when the sidebar lists its tables (re-select the database to refresh).
- Type SQL, press **Enter** to run it (**Shift+Enter** for a newline).
- Results are a plain, non-interactive table. All values are shown as text (simple query protocol).

Only one instance runs at a time: launching it again brings the running window forward
(`tauri-plugin-single-instance`). Dev builds use the app id with a `.dev` suffix, so `npm run tauri dev`
still runs alongside an installed release build.

## Connections

Connections are config-as-code in a TOML file, see [`connections.example.toml`](connections.example.toml).
Each entry has the same fields as a `pg_service.conf` service (`host`, `port`, `user`, `dbname`,
`password`, `sslmode`, `sslrootcert`), with libpq's defaults and `sslmode` meanings.

The app reads `$DB_VIEWER_CONFIG` if set, otherwise `~/.config/jerrys-db-viewer/connections.toml`.

Passwords go in the `password` field of each connection. Keep the config file outside the repo.
For rotated secrets (e.g. AWS Secrets Manager), use `password_command` instead: a shell command that
prints the password. It runs when a connection opens, its output is kept in memory (shared by all of
that connection's databases), and it runs again if the server rejects the cached password. It may take
up to 2 minutes, e.g. to log in through a browser; other tabs keep working meanwhile.

For databases behind a jump host, `tunnel_command` runs a tunnel (`ssh -L`, AWS SSM port forwarding,
`kubectl port-forward`…) while the connection is in use, with `hostaddr` pointing at its local end.
A connection with `confirm` shows that text and a **Connect** button when selected; nothing starts
until it's pressed, and it's asked again after Reconnect or when the tunnel closes.

While a connection opens, the sidebar shows what its commands print: everything from `tunnel_command`,
and only stderr from `password_command` (its stdout is the password). It clears once the tables load.

## Development

Needs Node and Rust (`mise install` picks up Rust from `mise.toml`).

```sh
npm install
npm run tauri dev      # run the app
npm run tauri build    # build DB Viewer.app
npm run release        # release build with the version stamped on the app icon
```

`npm run release` reads the version from `src-tauri/tauri.conf.json`, stamps it on the 1024px icon from
`src-tauri/icons/icon.icns` (`scripts/watermark-icon.swift`, macOS only, no dependencies), generates the icon
set into `src-tauri/target/release-icon/` and builds with it. The committed icons are never modified. Bump the
version in `tauri.conf.json` before releasing.
