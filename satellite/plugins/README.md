# MCPStore Client Plugins

This directory defines MCP client adapters as declarative plugins. Each plugin is a self-contained folder describing how to detect, configure, and integrate one coding client with MCPStore's gateway.

## Generated manifests — do not hand-edit

Every `<client-id>/plugin.toml` in this directory is **generated output**. Two inputs drive it, with mutually exclusive ownership (a field present in both is a generator error):

| Input | Owns | Change when |
|---|---|---|
| `agents.toml` | Upstream facts: `format`, `servers_key`, `supported_fields`, `command_shape`, `env_key`, `reject_disabled`, `type_map`, `[gateway_entry]`, `[discover]` config paths/dirs (incl. per-OS variants) | The upstream agent CLI changes its config layout. Transcribed from the maintained magpie / mcporter references; per-client source citations live in the file. |
| `overlays/<id>.toml` | Local metadata & policy: `plugin.label/description/plugin_version/icon`, `discover.cli_commands` | Local naming, version bumps, PATH detection. |

Regenerate and verify:

```sh
cargo run --manifest-path satellite/plugins-gen/Cargo.toml -- --root .          # write manifests
cargo run --manifest-path satellite/plugins-gen/Cargo.toml -- --root . --check # byte-exact drift lock (CI)
cargo test  --manifest-path satellite/plugins-gen/Cargo.toml                   # emitter golden tests
```

CI runs `--check` in the `rust` job. The mirror repo (`mcpstore-plugin/clients/`) receives the same bytes via `--also <mirror-clients-dir>`; its `index.json` and `dist/` remain governed by that repo's own release scripts.

Everything below describes the manifest format the generator emits.

## Plugin Structure

Each plugin is a folder containing:

```
<client-id>/
  plugin.toml    # Required: manifest describing client integration
  icon.svg       # Optional: client icon
```

The folder name **must** match `plugin.id` in the manifest.

## Manifest Specification

Every `plugin.toml` must conform to this structure:

### `[plugin]` (required)

- **`id`** (string, required): Unique identifier matching folder name. Must match `^[a-z][a-z0-9-]*$`.
- **`label`** (string, required): Human-readable client name (English).
- **`spec_version`** (integer, required): Must be `1` for this spec version.
- **`description`** (string, optional): Brief description of the client.
- **`icon`** (string, optional): Relative path to icon file (must resolve inside plugin folder).

### `[config]` (required)

- **`format`** (string, required): Configuration file format. Must be `"json"` or `"toml"`.
- **`servers_key`** (string, required): Top-level key where MCP servers are stored (e.g., `"mcpServers"`, `"context_servers"`).
- **`supported_fields`** (array of strings, required): Field names accepted in server entries. Any other field causes import rejection.
- **`command_shape`** (string, optional, default `"string"`): How the command field is represented:
  - `"string"`: Single string value (Claude, Cursor, Codex).
  - `"array"`: Array of strings with first element as executable (OpenCode).
- **`env_key`** (string, optional, default `"env"`): The key holding the environment map, when the client names it differently (OpenCode uses `"environment"`).
- **`type_map`** (table, optional): When present, an entry's `type` field must be one of these values, and the field it maps to (`"command"` or `"url"`) must be set. A `type` value outside the map is rejected. Examples: OpenCode `{ local = "command", remote = "url" }`; Pi `{ stdio = "command", http = "url" }`; omp `{ http = "url" }` (entries typed `sse` are refused).
- **`reject_disabled`** (boolean, optional, default `false`): If `true`, refuse to import entries with `enabled: false`.

### `[gateway_entry]` (optional)

If absent, this client does not support remote MCP servers (e.g., Claude Desktop's stdio-only limitation).

- **`url_key`** (string, optional, default `"url"`): Field name for gateway URL in generated entries.
- **`extra`** (table, optional): Additional fixed fields to include in gateway entries (e.g., OpenCode's `{ type = "remote", enabled = true }`).
- **`supports_remote`** (boolean, optional, default `true`): Whether client accepts remote servers. If `false`, gateway wiring fails with clear error.

### `[discover]` (at least one field required)

How to detect this client on the system:

- **`config_paths`** (array of strings, optional): Config file candidates in priority order. `~` is expanded. First existing file wins.
- **`config_paths_macos`** / **`config_paths_linux`** / **`config_paths_windows`** (array, optional): Platform-specific overrides for `config_paths`.
- **`config_dirs`** (array of strings, optional): Directories whose existence suggests the client. Fallback after config file search.
- **`config_dirs_macos`** / **`config_dirs_linux`** / **`config_dirs_windows`** (array, optional): Platform-specific overrides.
- **`cli_commands`** (array of strings, optional): CLI executables to search for on PATH. Last resort after files and directories.

At least one of `config_paths`, `config_dirs`, or `cli_commands` must be non-empty.

## Rules and Constraints

1. **Folder name = plugin ID**: Enforced at load time.
2. **Unknown fields are errors**: TOML parsing uses `deny_unknown_fields`. Typos fail loudly.
3. **Path rules**:
   - All `config_paths` and `config_dirs` must start with `~` or be absolute paths.
   - Relative paths are forbidden to prevent ambiguity.
   - Icon paths must resolve inside the plugin folder.
4. **Field validation**:
   - `id`: Must match `^[a-z][a-z0-9-]*$`.
   - `spec_version`: Must equal `1`.
   - `format`: Must be `"json"` or `"toml"`.
   - `command_shape`: Must be `"string"` or `"array"`.
5. **Import behavior**:
   - Server entries with fields not in `supported_fields` are rejected with named field list.
   - When `type_map` is set, a `type` value outside the map is rejected, and the mapped field must be present.
   - If `reject_disabled=true`, entries with `enabled: false` are skipped with clear message.
6. **Fail loud**: Malformed manifests, missing icon files, duplicate IDs, and incompatible `spec_version` all produce named errors. Plugins never silently fail.

## Source manifests vs installed plugins

- **This directory is the source, not the runtime.** The app bundles no plugins: these folders are generated here, published to the plugin market repo (`index.json` + `dist/<id>.zip`), and that market is the only distribution channel. The remaining `include_str!` references to these files in `src/` are test fixtures only.
- **Runtime registry**: `~/.mcpstore/plugins/<id>/`. On daemon start the market's discovery rules detect agent CLIs on the machine, and every hit missing on disk is installed from the market and enabled (see `agents::market::bootstrap_detected`). Unmatched clients are simply not installed; the user can install any market plugin manually later.
- **Third-party plugins** land in the same runtime registry and go through the identical `ManifestSetup` validation — one format, one code path.

## Validation

Before submitting:

1. Run `plugins-gen --check` — CI does the same, byte-exact against `agents.toml` + overlays.
2. Run `mcpstore plugin validate <plugin-folder>` to check manifest correctness against the runtime.
3. Test that `icon` (if present) resolves and is valid SVG.

## Examples

See the built-in client folders (`claude/`, `codex/`, `opencode/`, `cursor/`, `pi/`, `omp/`) for reference implementations covering all format variations.

## Future Work

- Multi-language labels (`label_zh`, `label_ja`)
- Enrich `agents.toml` from upstream references: per-OS config paths for cursor (mcporter has macOS/Windows/Linux variants), windsurf/vscode as clients 7 and 8
