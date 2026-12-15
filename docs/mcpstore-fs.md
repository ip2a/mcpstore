# mcpstore fs: a scope as a directory of executable tools

`mcpstore fs` publishes what one gateway mount serves — the whole store, or one agent's scope — as a real directory of plain files. A tool is an executable script: an agent reads its manual with `--help`, hands it named options or JSON, and pipes the result into the next command. Resources, skill files and prompt definitions are files that need no network to read. Every tool call goes to the gateway mount the directory was published from, and the gateway routes it and decides each time whether it is allowed. Nothing calls a service instance directly.

The layout, names, search, tool arguments and result selection follow [openai/mcpfs](https://github.com/openai/mcpfs) at revision `48b359f`. No file system driver is involved: a published directory is a copy, and it changes only when it is refreshed. Every difference from upstream is listed in [`UPSTREAM.md`](../satellite/cli/src/commands/fs/upstream/UPSTREAM.md).

## Publish

The machine that publishes needs the `mcpstore` CLI, a daemon whose services are connected, and a gateway mount.

```bash
curl -X POST 'http://127.0.0.1:1820/gateway/start?port=1830&path=/mcp'
mcpstore fs publish --scope store --mount http://127.0.0.1:1830/mcp --out ./store-fs
mcpstore fs publish --scope agent --agent research --mount http://127.0.0.1:1830/mcp/research --out ./research-fs
```

Without `--out`, a scope publishes to `~/.mcpstore/mcpfs/<scope>`: `store`, or `agent-<id>` for one agent's scope — one directory per scope.

`/mcp` serves the whole store. `/mcp/<client_id>` is the mount of a wired client and serves that agent's scope.

```
Publishing the store scope from http://127.0.0.1:1830/mcp to /Users/me/store-fs.
The directory is a copy of what the mount serves now: access revoked afterwards does not recall it.
Published /Users/me/store-fs (generation 1): 13 tools, 15 resources, 2 skill files, 2 prompts, 1 resource templates in 68 files, 92078 bytes
```

| Option | Meaning |
| --- | --- |
| `--scope store`, `--scope agent --agent ID` | The scope the mount must serve. A mount that serves another scope is refused, so a directory never holds another scope's tools. |
| `--mount URL` | `http` on this machine and `https` anywhere else; no user information, query or fragment. |
| `--out DIR` | Directory to create. It must not exist yet. Without it the scope publishes to `~/.mcpstore/mcpfs/<scope>` — `store`, or `agent-<id>` — one directory per scope. |
| `--resource URI` | A concrete URI of a listed resource template, published as a file. Repeatable. |
| `--max-resource-bytes N` | Largest resource published. Default 32 MiB. |
| `--max-total-bytes N` | Largest generation published. Default 512 MiB. |
| `--token-env NAME` | Environment variable that holds the mount's bearer token. Only its name is recorded; the value is read when a request is made. |

- The directory holds what the mount lists, no more and no less: a hidden tool is absent, a renamed tool appears under its public name, and a tool name that several services answer is one entry.
- A service of the scope that fails to list its resources degrades the publication: its name is printed as a warning, its entries are absent, and the rest publishes. A refresh after the service recovers adds its entries.
- Each resource is read once, through the mount, while publishing. A resource that fails to read or exceeds a limit publishes nothing.
- The generation is written to a private staging directory beside `--out` and moved into place when it is complete.
- On macOS and Linux the directories and entries are `0700` and the data files `0600`. On Windows the publisher gives the directory an access rule for its owner only; that code has not been run on Windows (see Platform status).
- The registration of the directory — its root, the mount's origin and path, the scope, the limits and the generation — is kept in `~/.mcpstore/fs/bindings.json`. It holds no credential.

## What the directory holds

```
store-fs/
  search                            # search entry; on Windows search.ps1
  tools/alpha_lookup                # every tool of the scope; on Windows tools/<name>.ps1
  alpha/tools/alpha_lookup          # the same tool in its service's view
  resources/accept/alpha/manual     # a text resource, as UTF-8
  resources/accept/alpha/logo       # a blob resource, as its decoded bytes
  resources/accept/alpha/multi      # several content blocks, as a JSON array
  resources/skill/alpha-guide/SKILL.md
  alpha/resources/accept/alpha/manual
  skills/alpha-guide/SKILL.md       # skill files are listed under skills/ too
  prompts/alpha_summary.json        # a prompt definition and its arguments
  alpha/prompts/alpha_summary.json
  .mcpstore/fs.json                 # the manifest: what each path holds
```

| Path | Holds | Network |
| --- | --- | --- |
| `tools/<name>`, `<service>/tools/<name>` | an executable script whose comment header is the tool's manual | when run |
| `search` | the search entry, with the index of the directory in it | never |
| `resources/…`, `skills/…` | resource and skill bytes, as upstream decodes them | never |
| `prompts/<name>.json` | `name`, `description` and `arguments` of a prompt | never |
| `.mcpstore/fs.json` | the generation, the scope, the services, the public items, and for every path its item, size and digest | never |

A tool served by several services, or by the gateway itself, has only the `tools/` entry: a service view would claim one fixed backend. Entries of different services that would take one path are told apart by their service's name (`alpha%3Aguide`); entries that still share a name, or differ only by case, take a short digest of their public name (`case~5d4bdbdf`). A device name such as `CON`, a colon and a trailing dot are percent-encoded in a name, so one catalog lays out the same paths on every platform.

## Snapshot and live

| Works with the gateway stopped | Needs the gateway |
| --- | --- |
| `search`, a tool's `--help`, reading a resource, a skill file or a prompt definition | running a tool, `fs render`, `fs publish`, `fs refresh` |

- A published directory is a copy. Access revoked afterwards — a service disabled, a tool hidden, a resource changed — does not change it; `mcpstore fs refresh` replaces it with what the mount serves now.
- Every request made from a directory states the scope it was published for. A mount re-pointed at another scope refuses the directory's requests, and a mount URL that was stopped and given to another gateway serves nothing to it.
- A directory copied to another machine, or moved, can still be read and searched. Its entries run only where it was published: publish it again there.
- The entries call the `mcpstore` that published or last refreshed them, by the path it had at that time. After the CLI is moved, run `mcpstore fs refresh` from its new path: the new entries name that path.

## Run a tool

`--help` prints the manual that the script's header holds:

```
NAME
  alpha_lookup

DESCRIPTION
  Look a city up in alpha's index.

SYNOPSIS
  alpha_lookup --help
  alpha_lookup [--pretty] TOOL_OPTIONS
  alpha_lookup [--pretty] < input.json
  alpha_lookup [--pretty] 'JSON_OBJECT'

OPTIONS
  --help  Show this page.
  --pretty[=true|false]  Indent JSON output. JSON defaults to one compact line.
  --  Pass remaining options to the tool. Use -- --pretty=VALUE or -- --help=VALUE.

INPUT SCHEMA
  --city (required)  string

OUTPUT SCHEMA
  No output schema supplied.
```

Bash, inside the directory:

```bash
./search lookup
./tools/alpha_lookup --help
echo '{"city": "Oslo"}' | ./tools/alpha_lookup
./tools/alpha_lookup --city Paris | tr a-z A-Z
./tools/alpha_shapes --shape structured | python3 -c 'import json, sys; print(json.load(sys.stdin)["flag"])'
```

The first line prints `tools/alpha_lookup`. The last two print `ALPHA LOOKUP: PARIS` and `True`.

Windows PowerShell, inside the directory:

```powershell
./search.ps1 lookup
./tools/alpha_lookup.ps1 --help
'{"city": "Oslo"}' | ./tools/alpha_lookup.ps1
Get-Content ../args.json -Raw | ./tools/alpha_lookup.ps1
./tools/alpha_lookup.ps1 --city Paris | ForEach-Object { $_.ToUpper() }
```

In a session the first line prints `tools/alpha_lookup.ps1`, the two piped calls print `alpha lookup: Oslo`, and the last prints `ALPHA LOOKUP: PARIS`.

`mcpstore fs --help` prints these lines. The entries' own calls, written out for either shell — the entry has its shell's name (`args.json` and `prompt-args.json` are JSON objects kept beside the directory, here `{"city": "Oslo"}` and `{"topic": "month"}`):

```bash
mcpstore fs invoke ./tools/alpha_lookup -- --city Paris          # on Windows: ./tools/alpha_lookup.ps1
mcpstore fs render ./prompts/alpha_summary.json --args-file ../prompt-args.json
```

Arguments follow upstream's `tool.sh`: `--name VALUE` or `--name=VALUE`; numbers, booleans, `null`, arrays and objects as JSON; one JSON object as the only argument, or on standard input; `--pretty` to indent; `--` ends the entry's own options, so `-- --pretty=false` sends `pretty` to the tool. With no argument a tool reads JSON from standard input; at a terminal it waits for it (Ctrl-D), unless the tool declares no parameters, when it is called with `{}`. An option a tool does not declare reaches the tool when its schema leaves additional properties open, and is refused here when the schema closes them.

In a PowerShell session the words are parsed before the entry sees them: `$true` arrives as `True`, `a,b` as a list, `$null` as nothing. Write JSON as a quoted string, or pipe a file in with `Get-Content -Raw`; PowerShell has no `<`. The manual of a `.ps1` entry ends with these lines.

| Exit code | Stream | Meaning |
| --- | --- | --- |
| 0 | stdout | The call's result: `structuredContent` when the wire JSON has that field, else the `content` array, or its text when that is one plain text block. |
| 1 | stdout | The tool reported an error: its whole result. |
| 1 | stderr | `[Error] <entry>: …` — the mount refused the request, returned a protocol error, could not be reached, or did not answer. Nothing is on stdout. |
| 2 | stderr | Wrong use, ending with `Run this tool with --help for usage.` The mount is not asked. |

A call is never retried. When the gateway's 45-second budget ends while the tool is still running, stdout carries the gateway's own error result (`call_timed_out`) with exit 1, and stderr says `<entry>: the tool may already have run: check its effect before calling it again`.

## Read, search and render

- Read a resource or a skill file with any file reader. `resources/accept/alpha/multi` is a JSON array of the content blocks of one reply.
- `./search [--tools] [--resources] [--skills] [--prompts] [--] QUERY` matches a case-insensitive literal substring in names and descriptions and prints the matching paths, relative to the directory. The default searches tools, resources and skills; `--prompts` is an mcpstore extension. No match prints nothing.
- A prompt file is its definition. `mcpstore fs render prompts/<name>.json --args-file FILE` asks the mount for the rendered prompt and prints the `prompts/get` result as JSON; `--args-file -` reads standard input, and without it the prompt is asked for without arguments. Whether a required argument is missing is the service's to judge. `--pretty` indents. A prompt the mount refuses ends with exit 1 and its error on stderr.

## Refresh

```bash
mcpstore fs refresh --root ./store-fs
```

The mount is read again and a new generation is built beside the directory. The old one is set aside and the new one takes its place only when it is complete, so the directory is never a half generation.

```
Refreshing the store scope from http://127.0.0.1:1830/mcp to /Users/me/store-fs.
Refreshed /Users/me/store-fs (generation 2): 13 tools, 15 resources, 2 skill files, 2 prompts, 1 resource templates in 68 files, 92078 bytes
```

Refresh is refused and the directory is left as it was when:

- no registration of this machine names the directory;
- the directory is not the exact generation that was published — a file was added, changed or removed, a mode was changed, or a link is inside;
- the mount cannot be reached, serves another scope, fails to list a kind outright, or a resource fails to read or exceeds a limit;
- another publish or refresh of the same directory is running;
- the old generation cannot be set aside, or the new one cannot take its place.

A refresh killed between its two renames leaves the directory absent for a moment; the next refresh finishes it from what is beside the directory. An entry called by its path in the meantime is refused with a message that names that refresh (see Failures). When nothing complete is left, nothing is deleted and the message names the paths.

## Failures and what they mean

Every failure is one line on stderr, exit 1 for a refused command and exit 2 for a wrong use of an entry; when the `mcpstore` an entry names is not there, the shell or the Windows entry reports it in the last two rows. These are the lines as they were measured; a port, a path or a count stands for its value in the run.

Publishing:

| Message | Cause |
| --- | --- |
| ``--mount http://127.0.0.1:1830/mcp serves the store scope, not the agent:research scope named by --scope and --agent; name the mount of that scope with --mount`` | the mount is not the one that serves the named scope |
| ``--mount http://127.0.0.1:1830/mcp must not carry user information; name a variable with --token-env``, ``… must not carry a query or a fragment``, ``--mount http://192.0.2.1:1830/mcp is not on this machine and must use https: a credential would be sent in the clear`` | the mount URL breaks a rule of the table above; what is repeated is never the credential |
| ``[Warn] demo1 could not be listed, so its entries are absent from this publication; a refresh after it recovers adds them`` | a service of the scope failed to list; the rest publishes around it |
| ``reading accept://alpha/logo: the resource is 264 bytes, over the 200 byte limit of this directory; publish again with --max-resource-bytes`` | a resource is over a limit; nothing is published |
| ``the mount's surface changed while its resources were being read; nothing was published. Run the command again`` | a list changed while the resources were read |
| `` store-fs exists. Publish takes over a directory that does not exist yet; refresh an existing one with `mcpstore fs refresh --root store-fs` `` | `--out` names a directory, or a link, that exists |
| ``the mount could not be reached: error sending request for url (http://127.0.0.1:1830/mcp) (client error (Connect))`` | no gateway listens at the mount |

Running an entry:

| Message | Cause |
| --- | --- |
| ``store-fs/tools/alpha_lookup: is not inside a directory this machine published with `mcpstore fs publish`. A directory copied from another machine carries no binding: publish it again`` | exit 2; the directory was copied or moved here, or was never published on this machine |
| ``store-fs/tools/alpha_lookup: is inside /Users/me/store-fs, which this machine published and which is not on disk now. Run `mcpstore fs refresh --root /Users/me/store-fs`: it finishes a refresh that stopped between its two renames`` | exit 2; a refresh was stopped between its two renames, or the directory was moved or deleted since it was published. The refresh finishes the one; in the other case it says what is missing and nothing is deleted |
| ``store-fs/tools/alpha_lokup: no such entry in /Users/me/store-fs. Run the directory's search entry to list what it published`` | exit 2; nothing is at that path inside a directory this machine published: a misspelt name, a file that was removed, or on Windows a tool entry named without its `.ps1`. The mount is not asked |
| ``store-fs/tools/delta_only: this file is not an entry its directory published. Run the directory's search entry to list what it published.`` | exit 2; a file placed in the directory by hand |
| ``store-fs/tools/alpha_lookup: line 123: /opt/homebrew/bin/mcpstore: No such file or directory``, then on macOS a second line ``store-fs/tools/alpha_lookup: line 123: exec: /opt/homebrew/bin/mcpstore: cannot execute: No such file or directory`` | printed by the shell, exit 127 on Debian 12's Bash 5 and 126 on macOS's Bash 3.2: the `mcpstore` that published the directory is no longer at its path. Run `mcpstore fs refresh --root store-fs` from where the CLI is now |
| ``mcpstore did not start: Exception calling "Start" with "1" argument(s): "An error occurred trying to start process 'C:\Users\me\bin\mcpstore' with working directory 'C:\scope-fs'. No such file or directory"`` | exit 1; a Windows entry with the cause of the line above. Its last sentence is the operating system's message. Measured under PowerShell 7 on Linux |
| ``--city needs a value. Use --city=VALUE for a value starting with --. Run this tool with --help for usage.`` | exit 2; wrong use; the mount is not asked |
| ``store-fs/tools/alpha_lookup: the mount refused the request (fs_binding_mismatch, HTTP 412): this request is bound to the store scope, but it is served by the agent:scale scope`` | the mount URL now serves another scope; publish a directory for that scope, or restore the mount |
| ``store-fs/tools/delta_only: the mount returned an error (-32602): Unknown tool: delta_only`` | the mount no longer serves the tool; refresh the directory |
| ``store-proxy-fs/tools/alpha_lookup: environment variable ACCEPT_GATEWAY_TOKEN, named by --token-env, is not set`` | the variable that holds the credential is missing from the environment |
| ``scale-fs/tools/svc07_lookup: the mount could not be reached: error sending request for url (http://127.0.0.1:1830/mcp/scale) (client error (Connect))`` | the gateway is gone; `--help`, search and plain reads still work |

Refreshing:

| Message | Cause |
| --- | --- |
| `` store-fs is not a published directory: no registration of this machine names it. A directory copied from another machine is published again with `mcpstore fs publish` `` | `--root` was never published here |
| ``store-fs is a link, not a published directory`` | `--root` is a link |
| `` store-fs: holds generation 3, but notes.txt is not in the manifest. Refresh replaces only the exact generation it published. Restore it, or move the entries you want to keep out of the way, delete it and publish it again with `mcpstore fs publish` `` | the directory changed since it was published. The difference is named: a file that is not in the manifest or is absent, one whose bytes or mode differ (``resources/accept/alpha/empty.txt is 1 bytes; the manifest states 0``), a link (``hosts is a link``), a directory it does not state |
| ``store-fs could not be set aside: Operation not permitted (os error 1). The directory is unchanged; run `mcpstore fs refresh --root store-fs` again`` | the old generation could not be renamed; the next refresh goes on from the journal |
| ``[Warn] .store-fs.mcpstore-backup-1b490a0d4a46b6edda18bd0853f7aff0 could not be removed: Permission denied (os error 13)`` then ``store-fs could not be set aside: File exists (os error 17). The directory is unchanged; run `mcpstore fs refresh --root store-fs` again`` | the backup name is taken by something the refresh may not remove; the new generation is discarded and the next refresh goes on from the journal |
| ``another publish or refresh holds this directory's lock (Resource temporarily unavailable (os error 35))`` | the same directory is being published or refreshed; the parenthesis is the operating system's text |
| ``an interrupted publication left no complete generation in place; nothing was deleted.`` | a kill left nothing complete in the root, the backup or the staging directory; the lines that follow state each of the three |

## Credentials and trust

- No credential is written to disk. The scripts, the manifest and the registry hold public names, paths and the scope; `--token-env` records a variable's name and its value is read from the environment when a request is made.
- Text that came from a service is data. A tool's name, description and schemas are comment lines above the fixed executable part, which calls `mcpstore fs invoke` with the script's own path and the words it was given. No remote text is evaluated as shell or PowerShell code.
- The entries call the mount from the machine they are on, with the access that machine has. A published directory adds no privilege: whoever can run an entry could call the same mount directly. It is a copy of the data the mount served, so give the directory the care that data deserves.
- A mount that is not on this machine must use `https`, and a credential is only ever sent to the origin named at publish time.

## Platform status

| Platform | State |
| --- | --- |
| macOS | Bash entries measured end to end on Darwin 27 (arm64) against an isolated daemon, gateway and twenty services in four scopes. |
| Linux | The same run on Debian 12 (arm64), as root and as an unprivileged user. |
| Windows entries (`.ps1`) | Measured under PowerShell 7.6 on Linux (arm64), with the Windows layout, the real driver, a real gateway mount and real services: started with `pwsh -File`, and called inside a session. |
| The CLI built for Windows, under Wine | The same end-to-end run driven by the CLI cross-built for `x86_64-pc-windows-gnu`, under WineHQ Wine 11 in an amd64 Debian 12 container on Rosetta: the Windows layout, the registry, its lock, refresh's renames, the stdin rule, the direct calls, Unicode arguments, the budget, and the offline behaviour. The library tests of the same build ran one by one under Wine: 283 passed, 2 failed (Wine's own file-sharing and letter-case behaviour on the run's filesystem), 50 left unjudged by the container emulator's trap at their exit. |
| Windows itself, and Windows PowerShell 5.1 | Not run. What only Windows itself answers — the directory's access rule, the replacement of a directory one of whose files is open, and PowerShell 5.1's reading of the entries — is unmeasured; everything else of the Windows branch ran under Wine (the row above). |

## License

The file-projection rules are Apache-2.0 code vendored from openai/mcpfs. The GitHub archives and the npm package `@ip2a/mcpstore` carry the upstream `LICENSE`, `NOTICE` and the source record under `licenses/`; mcpstore keeps its own license.
