// Runnable check for the authentication plan and config round trip of the
// service form, focusing on the system-keyring values (write-only: stored /
// absent / unknown, typed replacement, queued removal) and the per-grant
// client authentication methods. Runs the real helpers used by the UI.
// Run: node scripts/check-auth-plan.mjs
async function main() {
  const { createRequire } = await import("node:module")
  const { pathToFileURL } = await import("node:url")
  const WEB = pathToFileURL(`${import.meta.dirname}/..`).href
  const { createJiti } = createRequire(`${WEB}/package.json`)("jiti")
  const jiti = createJiti(pathToFileURL(`${WEB}/package.json`).href, {
    alias: { "@": `${WEB}/src` },
  })
  const {
    configToFields,
    DEFAULT_SERVICE_CONFIG_FIELDS,
    fieldsToConfig,
    getAuthPlan,
    movesKeyringSlot,
    usesKeyring,
  } = await jiti.import(`${WEB}/src/features/services/service-config-draft.ts`)

  let failures = 0
  function check(name, actual, expected) {
    if (JSON.stringify(actual) === JSON.stringify(expected)) {
      console.log(`ok   ${name}`)
    } else {
      failures += 1
      console.error(`FAIL ${name}: expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`)
    }
  }

  const machine = (overrides = {}) => ({
    ...DEFAULT_SERVICE_CONFIG_FIELDS,
    transport: "streamable-http",
    authMethod: "client_credentials",
    oauthClientId: "svc",
    ...overrides,
  })
  const prereg = (overrides = {}) => ({
    ...DEFAULT_SERVICE_CONFIG_FIELDS,
    transport: "streamable-http",
    authMethod: "oauth",
    oauthStrategy: "prereg",
    oauthClientId: "app",
    ...overrides,
  })
  const jwtBearer = (overrides = {}) => ({
    ...DEFAULT_SERVICE_CONFIG_FIELDS,
    transport: "streamable-http",
    authMethod: "jwt_bearer",
    oauthClientId: "app",
    oauthSubject: "user@example.com",
    oauthTokenEndpoint: "https://auth.example/token",
    ...overrides,
  })
  // Keyring entries of the plan as `kind:key:name`.
  const keyringPlan = (fields, keyring) =>
    getAuthPlan(fields, keyring).entries
      .filter((entry) => entry.nameKey)
      .map((entry) => `${entry.kind}:${entry.key}:${entry.nameKey}`)
  const SECRET_MISSING = "warning:authPlanKeyringMissing:authPlanKeyringNameClientSecret"
  const SECRET_STORED = "step:authPlanKeyringStored:authPlanKeyringNameClientSecret"
  const KEY_MISSING = "warning:authPlanKeyringMissing:authPlanKeyringNamePrivateKey"
  const KEY_STORED = "step:authPlanKeyringStored:authPlanKeyringNamePrivateKey"

  // Plan: a pre-registered confidential client.
  check("prereg + secret method, nothing stored", keyringPlan(prereg({ oauthClientAuthMethod: "client_secret_basic" })), [SECRET_MISSING])
  check(
    "prereg + secret method, stored",
    keyringPlan(prereg({ oauthClientAuthMethod: "client_secret_post" }), { client_secret_stored: true }),
    [SECRET_STORED],
  )
  check(
    "prereg + secret method, typed",
    keyringPlan(prereg({ oauthClientAuthMethod: "client_secret_post", oauthClientSecret: "s3cret" })),
    ["step:authPlanKeyringSaved:authPlanKeyringNameClientSecret"],
  )
  check(
    "prereg + secret method, removal queued",
    keyringPlan(prereg({ oauthClientAuthMethod: "client_secret_basic", oauthClearClientSecret: true }), { client_secret_stored: true }),
    ["warning:authPlanKeyringRemoved:authPlanKeyringNameClientSecret"],
  )
  check(
    "prereg + secret method, unreadable keyring claims nothing",
    keyringPlan(prereg({ oauthClientAuthMethod: "client_secret_basic" }), {}),
    [],
  )
  check("prereg public client has no keyring value", keyringPlan(prereg()), [])
  check(
    "CIMD never offers a secret",
    keyringPlan({ ...prereg(), oauthStrategy: "cimd", oauthClientAuthMethod: "client_secret_post" }),
    [],
  )

  // Plan: machine grant.
  check("machine secret, nothing stored", keyringPlan(machine()), [SECRET_MISSING])
  check(
    "machine private_key_jwt needs the signing key",
    keyringPlan(machine({ oauthClientAuthMethod: "private_key_jwt" })),
    [KEY_MISSING],
  )
  check(
    "machine private_key_jwt, key stored",
    keyringPlan(machine({ oauthClientAuthMethod: "private_key_jwt" }), { private_key_stored: true }),
    [KEY_STORED],
  )

  // Plan: jwt-bearer needs the signing key, plus a secret only with a secret method.
  check("jwt-bearer public client needs only the signing key", keyringPlan(jwtBearer()), [KEY_MISSING])
  check(
    "jwt-bearer secret method needs both",
    keyringPlan(jwtBearer({ oauthClientAuthMethod: "client_secret_post" }), { private_key_stored: true, client_secret_stored: false }),
    [KEY_STORED, SECRET_MISSING],
  )

  // An edit that moves the keyring slot detaches the stored value.
  check(
    "slot keyed by URL, identity, scopes, and grant members",
    [
      "url",
      "oauthStrategy",
      "oauthClientId",
      "oauthClientMetadataUrl",
      "oauthScopes",
    ].map((key) => movesKeyringSlot(prereg(), prereg({ [key]: `${key}-edited` }))),
    [true, true, true, true, true],
  )
  check("resource edit moves the slot", movesKeyringSlot(prereg(), prereg({ oauthAdvanced: { resource: "https://api.example" } })), true)
  check("unrelated edits keep the slot", movesKeyringSlot(prereg(), prereg({ oauthClientSecret: "x", oauthClearClientSecret: true, headersText: "X-Trace: 1", description: "renamed" })), false)
  check("scope order and spacing keep the slot", movesKeyringSlot(prereg({ oauthScopes: "read write" }), prereg({ oauthScopes: " write   read " })), false)
  check(
    "detached stored value is a warning, not 'stored'",
    keyringPlan(prereg({ oauthClientAuthMethod: "client_secret_basic" }), { client_secret_stored: true, detached: true }),
    ["warning:authPlanKeyringDetached:authPlanKeyringNameClientSecret"],
  )

  // Grants without keyring values.
  check("bearer uses no keyring value", usesKeyring({ ...DEFAULT_SERVICE_CONFIG_FIELDS, authMethod: "bearer", oauthClientSecret: "x" }), { secret: false, privateKey: false })

  // Config round trip: client authentication per grant.
  const fromConfig = (auth, authMethod) => configToFields({ transport: "streamable-http", url: "https://example.com/mcp", auth, auth_method: authMethod })
  const machineFields = fromConfig(
    { type: "oauth_client_credentials", client_id: "svc", client_auth_method: "private_key_jwt", jwt_signing_algorithm: "es256" },
    "client_credentials",
  )
  check("private_key_jwt loads", machineFields.oauthClientAuthMethod, "private_key_jwt")
  check("private_key_jwt round-trips with its algorithm", fieldsToConfig(machineFields).auth, {
    type: "oauth_client_credentials",
    client_id: "svc",
    client_auth_method: "private_key_jwt",
    jwt_signing_algorithm: "es256",
  })
  check("machine default is client_secret_post", fromConfig({ type: "oauth_client_credentials", client_id: "svc" }, "client_credentials").oauthClientAuthMethod, "client_secret_post")
  // Key order of the rebuilt grant is irrelevant: compare member by member.
  const sorted = (value) => JSON.stringify(value, Object.keys(value).sort())
  const jwtBearerConfig = { type: "oauth_jwt_bearer", client_id: "app", subject: "user@example.com", token_endpoint: "https://auth.example/token", client_auth_method: "client_secret_basic", issuer: "app" }
  check(
    "jwt-bearer secret method round-trips",
    sorted(fieldsToConfig({ ...jwtBearer(), oauthClientAuthMethod: "client_secret_basic", oauthJwtBearer: jwtBearerConfig }).auth),
    sorted(jwtBearerConfig),
  )
  check(
    "jwt-bearer public client omits client_auth_method",
    fieldsToConfig(jwtBearer()).auth.client_auth_method,
    undefined,
  )
  check(
    "public client selection drops a configured secret method",
    fieldsToConfig(jwtBearer({ oauthJwtBearer: { type: "oauth_jwt_bearer", client_auth_method: "client_secret_post" } })).auth.client_auth_method,
    undefined,
  )
  // A stale value from another grant must never reach the config.
  check(
    "private_key_jwt never lands on the authorization-code grant",
    fieldsToConfig(prereg({ oauthClientAuthMethod: "private_key_jwt" })).auth.client_auth_method,
    undefined,
  )
  check(
    "typed keyring values never serialize into the config",
    JSON.stringify(fieldsToConfig(machine({ oauthClientSecret: "s3cret", oauthPrivateKey: "PEM", oauthClearClientSecret: true }))),
    JSON.stringify(fieldsToConfig(machine())),
  )

  if (failures > 0) {
    console.error(`${failures} check(s) failed`)
    process.exitCode = 1
  } else {
    console.log("all auth plan checks passed")
  }
}

main()
