# Upstream source record

The file-projection rules in this directory are vendored from
[openai/mcpfs](https://github.com/openai/mcpfs) at revision
`48b359f59fb58b7d679594d42dadaa205fd2e62c` (2026-12-01, "Initial public
release"), licensed under Apache-2.0 (`NOTICE`: Copyright 2026, OpenAI).

- `LICENSE` and `NOTICE` are byte-for-byte copies. The GitHub archives and
  the npm package `@ip2a/mcpstore` ship both files and this record under
  `licenses/`. The vendored code stays Apache-2.0 and the rest of mcpstore
  keeps its own license.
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
| `tool.sh` | Line 74: the driver receives `fs invoke "$0" --entry --` instead of `invoke "$0"`. Upstream's helper dispatches on its first word and reads no options. This driver is a subcommand with options of its own, which would read the first word after the entry as one of them (`--help`): `--` makes every word a value, and `--entry` states that the script separated the words itself, so the driver does not guess that from their shape. A direct `mcpstore fs invoke ENTRY -- WORDS` is the same call without `--entry`: the words are separated here, and the entry's own `--` follows the command line's. |
| `tool/help.rs` | Header; `component` import path; `write_header` nests the `options` binding instead of a let-chain. |
| `tool/tests.rs` | Header; the captured helper argv starts with `fs invoke "$0" --entry --` (lines 75-78). The rest is byte-for-byte and not reformatted. |
| `tool.rs` | Crate error type instead of anyhow (`context` becomes `ok_or`/`map_err`); the `--fields` branch uses `args.first()` instead of a let-chain; the bash-driven tests run on Unix only (`cfg(all(test, unix))`. `advertised` names the filter upstream applies where it writes the header (an option table that does not fit the entry is not advertised), so that `fs invoke` and the Windows entry separate words by the same table; `default_stdin` gives them the default input of `tool.sh`; `input_from` reads the bytes of a pipeline from where the caller holds them. `powershell` is the Windows entry (below). |
| `result.rs` | New file for `mcp.rs::call`, `mcp.rs::resource_data` and `ioctl::write_result`. Reads wire JSON (`serde_json::Value`) instead of typed rmcp models, so an absent field stays different from an explicit `null`. |
| `catalog_budget.rs` | `Arc<Mutex<usize>>` becomes `Cell<usize>`: one publication runs on one task. `charge_page` and `heap_bytes` are not vendored; they meter the VFS runtime's decoded discovery pages. Error type. |
| `search.rs` | Index built from published entries instead of inode xattrs. The entry hands its words over behind `--` (`fs search "$0" -- "$@"`), for the reason given for `tool.sh`; otherwise `--help` would be the command line's. `--prompts` is an mcpstore extension; the default scope stays upstream's three namespaces. Row order: upstream namespaces, then the caller's tree order. The query is lowercased in `matching`, shared with the tests. "published" instead of "mounted" wording. Error type. One row is returned as bytes and the rows are ordered on their own, so `powershell` writes the same index for the Windows entry. |
| `tool/powershell.rs` | New, mcpstore's own: the Windows entries. See below. |
| `tree.rs` | `bounded`, `component`, `encode_bytes`, `uri_path`, `MAX_PROJECTED_NODES` and the path tests are upstream's. `Tree::build`/`Tree::merge` are re-expressed by `layout()` over a flat path table, with the same rules in the same order. `search.ps1` is a reserved root name on every platform, so one catalog lays out the same directory everywhere. See below. |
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
- `prompts`, `.mcpstore` and `search.ps1` join the reserved root names next to
  upstream's namespaces and `search`.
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

## Entries on Windows

Upstream ships Bash entries only. `tool/powershell.rs` is mcpstore's own
file: a PowerShell entry for each tool and one for the search, derived from
`tool.sh`. Both carry the help header of the Bash entry (the Windows manual
ends with lines on what differs), and both hand the driver the same words; a
Windows entry and a direct `fs invoke` leave the argument rules of `tool.sh` to
the driver (`driver.rs::separate`). The executable part is fixed text: every
byte a remote server wrote stays in the comment block above it, with U+2028
and U+2029 written as `\u2028` and `\u2029` (PowerShell reads both as line
ends inside a file), and the driver path is a base64 blob.

The words, and what a pipeline sent into the entry, reach the driver as one
envelope on an inheritable anonymous pipe named by `--pipe NUMBER`:
`{"args":"<base64 of the NUL-terminated words>","stdin":null}`, or
`"stdin":"<base64>"`. The driver inherits the entry's standard input and
reads it only once the arguments call for it.

Two rules come from what the host does with a script it starts itself
(`pwsh -File <entry>`), measured in PowerShell 7.4.2:

- Such a script is called by no statement, so `$MyInvocation.Line` is empty;
  the host runs it as `entry | Out-Default` and pipes the process's standard
  input into it. `$MyInvocation.PipelineLength` counts the commands after the
  script only, and neither a redirection nor an assignment shows in it. The
  entry takes an empty line for a started file, and nothing else.
- A script that names `$input` in its own body makes the host read the
  process's standard input from the start and wait for its end. That would
  take the input from the driver and never return on one that stays open. The
  entry names `$input` nowhere: it looks the variable up by name, in a
  function, and only once a statement of a session piped something in.

| | Bash entry | PowerShell entry |
|---|---|---|
| Option values | every word as written | a session parses its words before the entry sees them: `$true` arrives as `True`, `a,b` as one list (written with commas), `$null` as an empty word, a hashtable as its type name; a bare number keeps its text. `pwsh -File`, `-Command` and `mcpstore fs invoke` pass every word as text |
| `--` | the entry's own | a session's own: `--help` behind it still prints the manual |
| `< file` | reads the file | no `<` in PowerShell: pipe the input in |
| Piped input | the bytes | one line per object and a line end after each, UTF-8 |
| Output | the driver's bytes on the inherited handles | the same for a file the host starts; in a session the entry hands the bytes over as lines of text, so a redirection, an assignment or a pipeline takes them |
| No words at a console | prompts for JSON, or sends `{}` for a tool that declares no parameters | the same: the driver sees the console behind the entry's inherited input |
| A driver that is not there | the shell's error: one line and exit 127 from Bash 5.2 (Debian 12), two lines and exit 126 from Bash 3.2 (macOS); the entry ends with `exec "$driver"` | `mcpstore did not start: ...` on stderr, exit 1 |

Windows PowerShell 5.1 and Windows itself were not run. The Windows entries
were run end to end under PowerShell 7.6.10 on Linux (arm64): directories in
the Windows layout, published by this CLI with the publisher's four layout
choices (`cfg!(windows)` in `publish.rs`) set to Windows; the real driver of
the same source; a real gateway mount and real services. The entries were
started by `pwsh -File` and called inside a session: named arguments, one
JSON object, a file piped in, output piped into the next command, search,
help, wrong use, a tool's error, a call that outlives the gateway's budget,
and a call with the gateway stopped.

The CLI cross-built for `x86_64-pc-windows-gnu` (rustc 1.100.0) ran the same
end-to-end run itself, under WineHQ Wine 11.0.0 in an amd64 Debian 12
container on Rosetta (Docker Desktop on an Apple Mac): the Windows layout
published by that CLI, its registry (the profile it knows as its own, on
`drive_c`), its registry lock, its refresh's renames and journal recovery,
its stdin rule at a console and under a pipe, the direct calls of its
entries, Unicode arguments, the budget, and the behaviour with the gateway
stopped. This is Wine, not Windows: what only Windows itself answers — the
directory's access rule, the replacement of a directory one of whose files
is open, and PowerShell 5.1's reading of the entries — is still not
measured. The container's emulator ends some processes at their exit with
its own trap (exit 133); the harness counts such a process as judged only
when the command's own result is on record, and the library-test sweep of
the same binary keeps its trapped cases as unjudged rather than passed
(335 cases: 283 passed, 2 failed — one file-sharing and one letter-case
behaviour of Wine on the run's own filesystem, not of this code — 50
unjudged).

## Behaviour differences

What someone who used upstream would meet as different, each with its reason.
What is not listed here is the vendored rule, checked against upstream's own
test vectors. "Mount" below is upstream's; "the mount" is the gateway mount a
directory was published from.

Checked against upstream's code and found the same, so not in the table: the
argument rules of `tool.sh`, its manual, the selection of a result, and the
exit status (0 for a result, 1 with a tool's error result on stdout, 1 with an
error on stderr, 2 for wrong use: `tool.sh` and `ioctl/src/lib.rs` upstream,
`driver.rs` here).

| Behaviour | Upstream | Here | Why |
|---|---|---|---|
| Listing a namespace | read from the servers when the mount is made | the list as it was when the directory was published or last refreshed | no file system driver: the directory is plain files, the same on macOS, Linux and Windows |
| Reading a resource or a skill file | read on open, cached for up to 30 seconds, kept fresh by resource subscriptions where a server has them | read once through the mount while the directory is published; new bytes come with `mcpstore fs refresh` | the same; the gateway mount answers `resources/read` and has no subscriptions |
| New names and schemas | remount | `mcpstore fs refresh --root DIR` builds the new generation beside the old one and sets it in place when it is complete | there is no mount to repeat |
| Entry metadata | extended attributes (`user.mcp.*`) | `.mcpstore/fs.json`, one manifest for the directory | Windows has no xattrs; one file states the public name, size and digest of every path |
| A conflict name on disk | `tools/docs:search` | `tools/docs%3Asearch` | Windows rejects `:`; one catalog lays out the same paths on every platform |
| A device name, or a name ending in a dot | `CON`, `notes.` as written | `%43ON`, `notes%2E` | Windows reads the first as a device and drops the dot of the second |
| Names that differ only by case | two paths, as a case-sensitive file system tells them apart | a service directory named like a root (`Tools`) is `~server-Tools`; two paths that still differ only by case take a digest of their public name | APFS and NTFS do not tell them apart |
| One file under two paths | `resources/` and `skills/` are hard links to one inode | two files with the same bytes | hard links are not the same on every platform and file system |
| Skills | Skills extension manifests followed; advertised SHA-256 digests and sizes verified on open; dynamic skills enumerated; `skills/~scheme/<scheme>/…` for a skill of another scheme | the `skill://` resources the mount lists, read and written like any other resource | a gateway mount has no Skills extension; getting one would mean reaching past the gateway |
| A tool name two servers list | two entries: `tools/docs:search`, `tools/local:search` | one entry, `tools/<name>`, and no `<service>/tools/<name>` of it: a public tool of the mount is one name, routed by the gateway | a second entry, or a service view, would claim a fixed backend |
| Running a tool | `tool.sh` calls the mounted helper over ioctl; the daemon owns the MCP session | the entry calls `mcpstore fs invoke`, which calls the mount the directory was published from | each call is the gateway's to allow, in the scope it was published for |
| Scope | none: a mount is its servers | every request states the scope it was published for (`mcpstore-fs-binding`); a mount that serves another scope refuses it | a mount URL can be pointed at another scope after a directory was published |
| A call that does not answer | cancelled after five seconds | the gateway's 45-second budget ends the call and its error result is the tool's; the driver gives up on a mount that sends nothing for 120 seconds; nothing is retried | the call belongs to the gateway, not to the entry |
| Prompts | no file system mapping | `prompts/<name>.json` definitions, `mcpstore fs render`, `search --prompts` | mcpstore extension; the default search scopes stay upstream's three |
| Bearer token | `MCPFS_BEARER_TOKEN`, or a server's `--bearer-token-env VAR`, read by the mounting process | `--token-env NAME`: the name is recorded with the registration; the value is read from the environment when a request is made | the same idea; no credential is written to the directory or the registry |
| Size limits | 16 MiB per response, 64 MiB of catalog | the same two, and on disk 32 MiB per resource and 512 MiB per generation (`--max-resource-bytes`, `--max-total-bytes`) | a directory is real disk space that outlives the call |
| Entries | Bash | Bash on macOS and Linux, PowerShell (`.ps1`) on Windows | Windows has no Bash |

## Updating

Move the pinned revision and the SHA-256 column together: update the
compatibility vectors first (the tests named after upstream's), then re-read
this table against the new upstream files.
