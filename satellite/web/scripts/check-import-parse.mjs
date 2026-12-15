// Ad-hoc verification for parseImportedServiceConfig across the real-world
// paste formats reported by users. Run: node scripts/check-import-parse.mjs
async function main() {
  const { createRequire } = await import("node:module")
  const { pathToFileURL } = await import("node:url")
  const WEB = pathToFileURL(`${import.meta.dirname}/..`).href
  const { createJiti } = createRequire(`${WEB}/package.json`)("jiti")
  const jiti = createJiti(pathToFileURL(`${WEB}/package.json`).href, {
    alias: { "@": `${WEB}/src` },
  })
  const { parseImportedServiceConfig } = await jiti.import(
    `${WEB}/src/features/services/service-config-draft.ts`,
  )

  let failures = 0
  function eq(name, actual, expected) {
    const ok = JSON.stringify(actual) === JSON.stringify(expected)
    if (ok) console.log(`ok   ${name}`)
    else {
      failures += 1
      console.error(
        `FAIL ${name}\n  expected ${JSON.stringify(expected)}\n  got      ${JSON.stringify(actual)}`,
      )
    }
  }

  // 1. Standard wrapped JSON (Cursor / VS Code / .mcp.json style)
  const r1 = parseImportedServiceConfig(
    "json",
    `{
  "mcpServers": {
    "apifox-new-mcp": {
      "url": "https://apifox.com/api/v1/mcp",
      "headers": {
        "Authorization": "Bearer <access_token>",
        "X-Apifox-Api-Version": "2025-09-01"
      }
    }
  }
}`,
  )
  eq("1 name", r1.name, "apifox-new-mcp")
  eq("1 transport", r1.config.transport, "streamable-http")
  eq("1 url", r1.config.url, "https://apifox.com/api/v1/mcp")
  eq("1 headers kept", r1.config.headers["X-Apifox-Api-Version"], "2025-09-01")
  eq("1 bearer method", r1.config.auth_method, "bearer")

  // 2. Bare mcpServers fragment (no outer braces) — used to hard-fail
  const r2 = parseImportedServiceConfig(
    "json",
    `"mcpServers": {
    "apifox-new-mcp": {
      "headers": {
        "Authorization": "Bearer <access_token>",
        "X-Apifox-Api-Version": "2025-09-01"
      },
      "type": "http",
      "url": "https://api.apifox.com/mcp"
    }
}`,
  )
  eq("2 name", r2.name, "apifox-new-mcp")
  eq("2 transport", r2.config.transport, "streamable-http")
  eq("2 type folded", r2.config.type, undefined)
  eq("2 bearer method", r2.config.auth_method, "bearer")

  // 3. OpenCode style: type remote + enabled, $schema wrapper
  const r3 = parseImportedServiceConfig(
    "json",
    `{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "apifox-new-mcp": {
      "headers": {
        "Authorization": "Bearer <access_token>",
        "X-Apifox-Api-Version": "2025-09-01"
      },
      "type": "remote",
      "enabled": true,
      "url": "https://api.apifox.com/mcp"
    }
  }
}`,
  )
  // "mcp" wrapper is not mcpServers — entry itself becomes the config, but
  // the inner server entry still normalizes when passed as the whole doc
  // only if it has command/url. Here config = the inner entry object.
  eq("3 transport (remote normalized)", r3.config.transport, "streamable-http")
  eq("3 url", r3.config.url, "https://api.apifox.com/mcp")
  eq("3 enabled dropped", r3.config.enabled, undefined)
  eq("3 type dropped", r3.config.type, undefined)

  // 3b. Same OpenCode body pasted into the TOML tab → auto-detected as JSON
  const r3b = parseImportedServiceConfig(
    "toml",
    `{
  "mcpServers": {
    "apifox": { "type": "http", "url": "https://api.apifox.com/mcp" }
  }
}`,
  )
  eq("3b cross-format transport", r3b.config.transport, "streamable-http")

  // 4. Claude desktop stdio one-liner with env alias
  const r4 = parseImportedServiceConfig(
    "json",
    `{
  "mcpServers": {
    "filesystem": {
      "command": "npx -y @modelcontextprotocol/server-filesystem .",
      "environment": { "NODE_ENV": "production" },
      "cwd": "/tmp/work"
    }
  }
}`,
  )
  eq("4 transport", r4.config.transport, "stdio")
  eq("4 command split", r4.config.command, "npx")
  eq("4 args split", r4.config.args, ["-y", "@modelcontextprotocol/server-filesystem", "."])
  eq("4 environment folded", r4.config.env.NODE_ENV, "production")
  eq("4 cwd folded", r4.config.workingDir, "/tmp/work")

  // 5. JSONC with comments + trailing comma + sse type
  const r5 = parseImportedServiceConfig(
    "json",
    `{
  // my server
  "mcpServers": {
    "linear": {
      "type": "sse", /* legacy */
      "url": "https://mcp.linear.app/sse",
    },
  }
}`,
  )
  eq("5 name", r5.name, "linear")
  eq("5 transport", r5.config.transport, "streamable-http")

  // 6. Smithery style
  const r6 = parseImportedServiceConfig(
    "json",
    `{
  "mcpServers": {
    "deepwiki": {
      "transport": "streamable-http",
      "url": "https://mcp.deepwiki.com/mcp"
    }
  }
}`,
  )
  eq("6 transport", r6.config.transport, "streamable-http")
  eq("6 auth_method untouched", r6.config.auth_method, undefined)

  // 7. TOML round trip
  const r7 = parseImportedServiceConfig(
    "toml",
    `[mcpServers.filesystem]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "."]`,
  )
  eq("7 name", r7.name, "filesystem")
  eq("7 transport inferred", r7.config.transport, "stdio")

  // 8. Windows path with spaces: a drive-letter head is a path, not a command line
  const r8 = parseImportedServiceConfig(
    "json",
    `{
  "mcpServers": {
    "github": {
      "command": "C:\\\\Program Files\\\\nodejs\\\\npx.cmd",
      "args": ["-y", "@modelcontextprotocol/server-github"]
    }
  }
}`,
  )
  eq("8 command kept whole", r8.config.command, "C:\\Program Files\\nodejs\\npx.cmd")
  eq("8 args untouched", r8.config.args, ["-y", "@modelcontextprotocol/server-github"])

  if (failures > 0) {
    console.error(`${failures} check(s) failed`)
    process.exitCode = 1
  } else {
    console.log("all import-parse checks passed")
  }
}

main()
