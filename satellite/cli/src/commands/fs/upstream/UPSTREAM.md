# Upstream source record

The file-projection rules in this directory are vendored from
[openai/mcpfs](https://github.com/openai/mcpfs) at revision
`48b359f59fb58b7d679594d42dadaa205fd2e62c` (2026-12-01, "Initial public
release"), licensed under Apache-2.0 (`NOTICE`: Copyright 2026, OpenAI).

- `LICENSE` and `NOTICE` are byte-for-byte copies. Every distribution of this
  software ships both files; the vendored code stays Apache-2.0 and the rest of
  mcpstore keeps its own license.
- Upstream is a `publish = false` workspace in edition 2024. The vendored files
  live in this edition 2021 crate, so let-chains are nested `if`/`&&`.
- Upstream paths below are relative to the repository root. SHA-256 values are
  those of the original files at the pinned revision.

## What is vendored, what is not

Vendored: the pure rules that decide how a catalog looks on disk and how a tool
script, its help and its arguments behave.

Not vendored: `fusefs/`, `virtiofs/`, `ioctl/`, the VFS runtime (`Tree`, `Node`,
`Paths`, inodes, xattrs, `add_search`), sessions and transports, the Skills
extension discovery, and every rmcp model. This crate already depends on one
rmcp; upstream pins `=3.6.0`, this crate `=3.12.1`.

## Original files

| Upstream path | SHA-256 | Used |
|---|---|---|
| `vfs/src/tree.rs` | `f160bb3bb1aa4f70f3478369d619f1478919e68ef5b111b7f056df5a4503269b` | 18 `NAMESPACES`; 55 `inode/directory` is a directory; 98-171 `bounded`, `component`, `encode_bytes`, `uri_path`; 172 `MAX_PROJECTED_NODES`; 298-317 `insert_resource`; 353-404 `Tree::build`; 407-503 `Tree::merge`; tests 614-641, 643-661, 663-679 |
| `vfs/src/search.rs` | `1dcdd3a03551d20d2d1f835f8242aef3120eee550e943fa0890e7ac9e27bd5a1` | whole file (177 lines) |
| `vfs/src/catalog_budget.rs` | `952dc2362d19593153914735c151b25ab0cbc80a47220c783c29d38977c05872` | 8 `MAX_CATALOG_BYTES`; 12-37 `CatalogBudget`; test 89-97 |
| `vfs/src/catalog_budget/writer.rs` | `391bc09162a80b28be1a08663b6de87b66f573623a7594c64f18d7709c863864` | whole file (42 lines) |
| `vfs/src/tool.rs` | `4e7dda394e65745850b66c46675a91bcc5908a4907ebc82286ecfb1a236d9da8` | whole file (203 lines) |
| `vfs/src/tool/help.rs` | `129c2bd1c62ce660c9c627d3c626b0495b0cc09b9bbfb476527f4ed2a0dd6fba` | whole file (518 lines) |
| `vfs/src/tool/tests.rs` | `668dd4558908765c0557f0aa2c622e2b553a21d5b88967d2193cc96fb13668b3` | whole file (427 lines) |
| `vfs/src/tool.sh` | `2be0d1fa1b28c09d8adfaed3f14de467818be9fc753abb5808462764e2bdc066` | whole file (90 lines) |
| `vfs/src/mcp.rs` | `d72b3ee7f134a3b50a980ca7f84257efd42808d6fa317ab62e32862889763d72` | 740-793 `resource_data`; 795-825 `call` (result selection) |
| `ioctl/src/lib.rs` | `04f5cc51ccef539e3cc9c5d9ff06855bc04cdc01b6abc4f660a95ef806408a3d` | 332-361 `write_result`; test 367-379 |
| `vfs/src/lib.rs` | — | 32 `MAX_TOOL_INPUT` |
| `LICENSE` | `cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30` | byte-for-byte |
| `NOTICE` | `b731793585df52868aaa6689156b5830f87ae4b2914cf7b8bc142eea39a8114e` | byte-for-byte |

Dependencies of the vendored code: `serde_json`, `sha2` (overlong names and
URIs), `base64` (resource blobs), `blake3` (short disambiguation digests). The
first three are upstream's; `blake3` is this crate's.

## Local changes per file

Every file starts with a `Vendored from openai/mcpfs` header that names its
changes. The record below is the complete list.

| File | Changes |
|---|---|
| `LICENSE`, `NOTICE` | None. |
| `tool.sh` | Line 74: the driver receives `fs invoke "$0"` instead of `invoke "$0"`. |
| `tool/help.rs` | Header; `component` import path; `write_header` nests the `options` binding instead of a let-chain. |
| `tool/tests.rs` | Header; the captured helper argv starts with `fs invoke` (lines 75-78). The rest is byte-for-byte and not reformatted. |
| `tool.rs` | Crate error type instead of anyhow (`context` becomes `ok_or`/`map_err`); the `--fields` branch uses `args.first()` instead of a let-chain; the bash-driven tests run on Unix only (`cfg(all(test, unix))`). |
| `result.rs` | New file for `mcp.rs::call`, `mcp.rs::resource_data` and `ioctl::write_result`. Reads wire JSON (`serde_json::Value`) instead of typed rmcp models, so an absent field stays different from an explicit `null`. |
| `catalog_budget.rs` | `Arc<Mutex<usize>>` becomes `Cell<usize>`: one publication runs on one task. `charge_page` and `heap_bytes` are not vendored; they meter the VFS runtime's decoded discovery pages. Error type. |
| `search.rs` | Index built from published entries instead of inode xattrs. `--prompts` is an mcpstore extension; the default scope stays upstream's three namespaces. Row order: upstream namespaces, then the caller's tree order. The query is lowercased in `matching`, shared with the tests. "published" instead of "mounted" wording. Error type. |
| `tree.rs` | `bounded`, `component`, `encode_bytes`, `uri_path`, `MAX_PROJECTED_NODES` and the path tests are upstream's. `Tree::build`/`Tree::merge` are re-expressed by `layout()` over a flat path table, with the same rules in the same order. See below. |
| `mod.rs` | New: crate error type, `ensure!`/`bail!` without anyhow, `MAX_TOOL_INPUT`. |

### `tree.rs`: from an inode tree to a real directory

Upstream builds one inode tree per service (`Tree::build`), then links them into
merged namespaces (`Tree::merge`). Every remote entry is a file there; xattrs
carry its metadata. A real directory on three platforms needs the same names
without inodes, so `layout()` keeps the rules and changes the bookkeeping:

- `~value` relocation looks at a file's own service only, as `Tree::build` does
  per service tree. A path that only another service extends is a merge
  conflict and takes service labels.
- Merge conflicts are decided top-down, as `Tree::merge` recurses: a merged
  name provided by several services is a conflict when one is a file, or a
  skill directory with its own `SKILL.md`. Each service takes
  `{label}:{name}`; a directory takes the label so `SKILL.md` keeps its files.
  A directory shared without a conflict merges.
- A public tool served by several display services is one identity here. It
  has no single service, so it keeps the plain name in a conflict. Upstream has
  no such entry: two servers listing one tool are two files.
- The logical name `{label}:{name}` is written `{label}%3A{name}`, because
  Windows rejects `:`. Upstream writes the colon.
- `portable()` applies the Windows rules to every component on every platform:
  device names (`CON`, `COM1`, …) and a trailing dot are percent-encoded.
- Service directories that match a reserved root name are detected
  case-insensitively (`Tools` becomes `~server-Tools`), service directories
  that differ only by case take a digest, and the final check rejects a
  directory and a file whose paths differ only by case. Upstream targets
  case-sensitive Linux filesystems and compares exactly. The comparison
  lowercases ASCII only, which is complete: `component` percent-encodes every
  other byte, so an on-disk name is always ASCII (`finish` refuses any other)
  and two names that differ only by Unicode normalization stay two files.
- `prompts` and `.mcpstore` join the reserved root names next to upstream's
  namespaces and `search`.
- A resource advertised as `mimeType: inode/directory` is upstream's
  `Kind::Directory`: it keeps its place when its own longer paths follow (a
  file moves under `~value`), the entries below it are its children, and in a
  merge conflict it takes its service label exactly as a file does. Upstream
  keeps such a directory's metadata in xattrs; here it is an empty directory.
  `Layout::directories` maps it to its placement, so the search index lists it
  like any other resource, as upstream's `add_search` walks every node.
- Two entries of one service at one path, and names that differ only by case,
  take a digest of their public key. Upstream never produces these on its
  filesystem model.
- The node limit counts the directories and files actually written. Upstream
  reserves `(depth + 1) * projections` nodes per distinct path up front.

Not vendored from upstream's resource handling: the size and SHA-256 check of
Skills-extension manifests. A gateway mount lists `skill://` resources but has
no Skills extension, so there is no manifest to verify against.

## Updating

Move the pinned revision and the SHA-256 column together: update the
compatibility vectors first (the tests named after upstream's), then re-read
this table against the new upstream files.
