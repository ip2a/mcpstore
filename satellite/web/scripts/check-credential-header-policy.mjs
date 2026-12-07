// Regression check for the credential-header policy that gates the services
// panel first-login pathway. Runs the real helper used by the UI (no browser).
// Run: npm run check:auth-policy
async function main() {
  const { createRequire } = await import("node:module")
  const { pathToFileURL } = await import("node:url")
  const WEB = pathToFileURL(`${import.meta.dirname}/..`).href
  const { createJiti } = createRequire(`${WEB}/package.json`)("jiti")
  const jiti = createJiti(pathToFileURL(`${WEB}/package.json`).href, {
    alias: { "@": `${WEB}/src` },
  })
  const { hasExplicitCredentials } = await jiti.import(
    `${WEB}/src/features/services/credential-headers.ts`,
  )

  let failures = 0
  function check(name, actual, expected) {
    if (actual === expected) {
      console.log(`ok   ${name}`)
    } else {
      failures += 1
      console.error(`FAIL ${name}: expected ${expected}, got ${actual}`)
    }
  }

  // Credential headers are recognized case-insensitively and never get a
  // new login / dynamic client registration started for them.
  check("X-API-Key is a credential", hasExplicitCredentials({ headers: { "X-API-Key": "secret" } }), true)
  check("x-api-key lowercase is a credential", hasExplicitCredentials({ headers: { "x-api-key": "secret" } }), true)
  check("X-Api-Key mixed case is a credential", hasExplicitCredentials({ headers: { "X-Api-Key": "secret" } }), true)
  check("X-Auth-Token is a credential", hasExplicitCredentials({ headers: { "X-Auth-Token": "secret" } }), true)
  check("Authorization is a credential", hasExplicitCredentials({ headers: { Authorization: "Bearer t" } }), true)
  check("cookie is a credential", hasExplicitCredentials({ headers: { cookie: "session=1" } }), true)
  check("padded name is trimmed", hasExplicitCredentials({ headers: { " X-API-Key ": "secret" } }), true)
  check("auth config is a credential", hasExplicitCredentials({ auth: { type: "oauth_client_credentials" } }), true)
  check("null auth config is not a credential", hasExplicitCredentials({ auth: null, headers: {} }), false)

  // Ordinary business headers do not block login.
  check("trace header is not a credential", hasExplicitCredentials({ headers: { "X-Trace-Id": "1" } }), false)
  check("content type is not a credential", hasExplicitCredentials({ headers: { "Content-Type": "application/json" } }), false)
  check("business + credential-free headers can log in", hasExplicitCredentials({ headers: { "X-Request-Id": "a", Accept: "application/json" } }), false)
  check("URL-only config can log in", hasExplicitCredentials({}), false)
  check("null config can log in", hasExplicitCredentials(null), false)
  check("array config can log in", hasExplicitCredentials([1]), false)

  if (failures > 0) {
    console.error(`${failures} check(s) failed`)
    process.exitCode = 1
  } else {
    console.log("all credential-header policy checks passed")
  }
}

main()
