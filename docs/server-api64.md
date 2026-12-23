# Rex Server API 42 through 64 compatibility

Rex Rune offers API **0 through 64**. Each connection uses the revision
chosen in WELCOME, even when `server.version` reports a higher ceiling.
[API 38-41](server-api41.md) covers the previous range.

## Server and catalog

The disposable server reported `1.1.0-preview.2`, commit
`be7e4dfeaaa349aba882553a7f6ea50d7ee983e2`, `linux_amd64`, `dirty: false`,
built Dec 21, 2026 at 20:13:02 UTC, API revision 64.

| File | SHA-256 |
| --- | --- |
| `rex` | `a7d4dc5e981559cbef7ec544705bc9c7fdfde58f20ede385b65b429fcdb3d371` |
| `help.json` | `037642237f8273156fdb2ce72ffa3f15341b0211a5c30e2a23200fc125db30ca` |
| `version.json` | `050668082a938c740806ebaaa64392f51d4f0e58503da80531c34c76f85a1894` |

`vendor/rexrs/codegen/help.json` is `rex api list --json`, byte-identical
to this server's `/api/help`. `version.json` is `rex api call server.version`.
Both came from the private Unix endpoint with `--autostart=false -S <endpoint>`.
Regenerate from those files with `python3 codegen/generate.py` in
`vendor/rexrs`. The catalog grew from 409,725 to 467,468 bytes. Two control
methods were added (`server.plugin_restart`, `session.open_items`) and one
block creator (`com.superlogical.viewer`) joined the five existing creators.

## Wire changes since API 41

The catalog and generated types show these additions through API 64; the
server translates older revisions, so Rune keeps its existing revision gates
and only uses the new behavior where it is available.

| Area | Change | Rex Rune |
| --- | --- | --- |
| Block metadata | `session::Block` and `session::LayerBlock` gain `host`, `availability`, `ui`, `drag` and `drop`. Availability carries `state`, `reason`, optional `message` and `retry_at`. | The SDK decodes them. A view block is rendered as a terminal when `ui` lists `"terminal"`, falling back to the terminal creator when `ui` is empty. The pane explains blocks with no supported interface or with unavailable state. |
| Block creators | Creators gain `plugin` and `availability`; `block_creator.list` gains `generation` and `block_creators_changed`; unavailable creators refuse new blocks with `block_unavailable`. A new `com.superlogical.viewer` creator offers the `file` flavor. | Generated types only. `block_availability_changed` refreshes the view while connected. |
| Server status and plugins | `server.status`, `session.status` and `session.bootstrap.server_status` gain plugin process details (`plugins`, `plugins_generation`, `network_plugins`). `server.plugin_restart` restarts a named plugin. Device policy gains `network_plugins` (servers older than API revision 57 omit it; from 57 listeners may also be turned off while running). | Generated types only. |
| Opening items | `session.open_items` opens files, URLs or blocks in a flavor, optionally at an index, with an opener, direction and creation key. `com.superlogical.viewer.file` opens typed items; `com.superlogical.viewer.open` reports `declined` or refuses with `refused`. | Generated types only. The client still opens panes through its existing creation path; items opened from a browser block arrive as ordinary runtime blocks. |
| Drag and drop | File browser and viewer blocks gain drag/drop methods, and `com.superlogical.terminal.drop` accepts dropped items at a cell position. | Generated types only; not wired into the v1 pane UI. |
| Data channel | `data.connect` accepts a `channel_nonce`. | Generated types only; existing channel resume is unchanged. |
| Block calls | `block.method` accepts standard terminal-renderer short names (`resize`, `set_theme`, `reset`, `clear`) on plugin blocks that present the terminal UI, and terminal input accepts ordered paste/key `parts`. | Rune routes those standard methods through `block.method` for plugin blocks and keeps the terminal creator's full method names for its own blocks. |

## Terminal-UI plugin blocks

The live probe created a `com.superlogical.fs.browser` block and several
`com.superlogical.viewer.file` blocks (text, CSV, JSON, binary hex and PNG).
All reported `ui: ["terminal"]`. They received `data.connect` with
`data_ref_id: "terminal"` and rendered in the same Ghostty pane as the shell.

The terminal creator's full method names are **not** callable on plugin
blocks: `com.superlogical.terminal.resize` and
`com.superlogical.terminal.set_theme` returned `rpc_status=409` (`conflict`).
The same operations succeeded through `block.method` with the short method
names `resize`, `set_theme`, `reset`, `clear` (and `size` returned the resized
dimensions). Rune's `terminal_request` helper therefore sends the terminal
creator's full name for `com.superlogical.terminal` blocks and `block.method`
for plugin blocks.

Classification is intentionally narrow:

- a non-empty `ui` containing `"terminal"` renders as a terminal;
- a non-empty `ui` without `"terminal"` (including only unknown kinds) is an
  unsupported interface, with a pane message naming the offered kinds;
- an empty or absent `ui` falls back to `creator_name == "com.superlogical.terminal"`,
  preserving servers older than API 64;
- terminal-only features (activity, ports, Program Resume, clipboard copies,
  terminal titles and shell-specific inputs) stay limited to blocks made by
  the terminal creator.

## Live verification

Against the disposable preview.2 server (API 64), Rune:

- rendered a file browser and opened `sample.csv` from it with keyboard
  selection, producing a new viewer block in the same window;
- rendered text, CSV table, JSON tree, binary hex and a 2×2 PNG viewer
  through the terminal stream (Kitty graphics for the image);
- sent controller resize and theme declarations to plugin blocks via
  `block.method` and confirmed the block's `size` changed;
- drove the browser (`r`/`R`, `shift+r`, arrows) and toggled a viewer's hex
  mode (`x`) through ordinary pane input;
- kept the existing shell pane working for input and output.

`rex capture` on a freshly created plugin terminal block is blank until a
resize starts the plugin's renderer, as with any terminal program that has
not drawn yet.

The SDK tests cover the API 64 additions in
`vendor/rexrs/tests/api_64.rs`; connection and headless UI tests cover
classification, worker/ticket creation, standard-method routing, terminal-only
isolation and fallback copy.
