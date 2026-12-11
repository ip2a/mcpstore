// Runnable check for the authentication plan and config round trip of the
// service form, focusing on the system-keyring values (write-only: stored /
// absent / unknown, typed replacement, queued removal) and the per-grant
// client authentication methods. Runs the real helpers used by the UI.
// Run: node scripts/check-auth-plan.mjs
async function main() {
  const { createRequire } = await import("node:module")
  const { pathToFileURL } = await import("node:url")
  const { readFileSync } = await import("node:fs")
  const { resolve } = await import("node:path")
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
  const { authFailureHintKey, isAuthFailure } = await jiti.import(
    `${WEB}/src/features/services/auth-failure-hint.ts`,
  )
  const { dictionaries } = await jiti.import(`${WEB}/src/generated/i18n-dictionaries.ts`)

  let failures = 0
  function check(name, actual, expected) {
    if (JSON.stringify(actual) === JSON.stringify(expected)) {
      console.log(`ok   ${name}`)
    } else {
      failures += 1
      console.error(
        `FAIL ${name}: expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`,
      )
    }
  }

  // Capture the actual POST without touching the user's daemon or OAuth state.
  const { addServiceFromConfig } = await jiti.import(`${WEB}/src/lib/api/service-config.ts`)
  const savedFetch = globalThis.fetch
  const storage = Object.getOwnPropertyDescriptor(globalThis, "localStorage")
  try {
    Object.defineProperty(globalThis, "localStorage", { configurable: true, value: { getItem: () => null } })
    const base = { transport: "streamable-http", url: "https://example.invalid/mcp" }
    const grant = { type: "oauth_authorization_code" }
    let posted
    globalThis.fetch = async (path, options) => {
      if (path === "/api/config?format=native") {
        return Response.json({ success: true, data: { mcpServers: { ali: base } } })
      }
      if (path !== "/api/services/ali" || options.method !== "POST") throw new Error(`Unexpected request ${path}`)
      posted = JSON.parse(options.body)
      return Response.json({ success: true, data: {} })
    }
    const config = fieldsToConfig(configToFields({ ...base, auth_method: "auto", auth: grant }))
    await addServiceFromConfig({ name: "ali", scope: { type: "agent", agent_id: "codex" }, config })
    check("adding logged-in service in another scope preserves shared base", posted, {
      ...base, _mcpstore: { scopes: { agents: { codex: { config: { auth: grant } } } } },
    })
  } finally {
    globalThis.fetch = savedFetch
    if (storage) Object.defineProperty(globalThis, "localStorage", storage)
    else delete globalThis.localStorage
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
    getAuthPlan(fields, keyring)
      .entries.filter((entry) => entry.nameKey)
      .map((entry) => `${entry.kind}:${entry.key}:${entry.nameKey}`)
  const SECRET_MISSING = "warning:authPlanKeyringMissing:authPlanKeyringNameClientSecret"
  const SECRET_STORED = "step:authPlanKeyringStored:authPlanKeyringNameClientSecret"
  const KEY_MISSING = "warning:authPlanKeyringMissing:authPlanKeyringNamePrivateKey"
  const KEY_STORED = "step:authPlanKeyringStored:authPlanKeyringNamePrivateKey"
  const SECRET_ENTER = "warning:authPlanKeyringEnter:authPlanKeyringNameClientSecret"
  const KEY_ENTER = "warning:authPlanKeyringEnter:authPlanKeyringNamePrivateKey"

  // Plan: a pre-registered confidential client. A service not added yet has
  // no keyring slot: it is asked to enter the value, not told one is missing.
  check(
    "prereg + secret method, service not added yet",
    keyringPlan(prereg({ oauthClientAuthMethod: "client_secret_basic" })),
    [SECRET_ENTER],
  )
  check(
    "prereg + secret method, absent",
    keyringPlan(prereg({ oauthClientAuthMethod: "client_secret_basic" }), {
      client_secret_stored: false,
    }),
    [SECRET_MISSING],
  )
  check(
    "prereg + secret method, stored",
    keyringPlan(prereg({ oauthClientAuthMethod: "client_secret_post" }), {
      client_secret_stored: true,
    }),
    [SECRET_STORED],
  )
  check(
    "prereg + secret method, typed",
    keyringPlan(
      prereg({ oauthClientAuthMethod: "client_secret_post", oauthClientSecret: "s3cret" }),
    ),
    ["step:authPlanKeyringSaved:authPlanKeyringNameClientSecret"],
  )
  check(
    "prereg + secret method, removal queued",
    keyringPlan(
      prereg({ oauthClientAuthMethod: "client_secret_basic", oauthClearClientSecret: true }),
      { client_secret_stored: true },
    ),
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
    keyringPlan({
      ...prereg(),
      oauthStrategy: "cimd",
      oauthClientAuthMethod: "client_secret_post",
    }),
    [],
  )

  // Plan: machine grant.
  check("machine secret, service not added yet", keyringPlan(machine()), [SECRET_ENTER])
  check("machine secret, absent", keyringPlan(machine(), { client_secret_stored: false }), [
    SECRET_MISSING,
  ])
  check(
    "machine private_key_jwt asks for the signing key",
    keyringPlan(machine({ oauthClientAuthMethod: "private_key_jwt" })),
    [KEY_ENTER],
  )
  check(
    "machine private_key_jwt, key absent",
    keyringPlan(machine({ oauthClientAuthMethod: "private_key_jwt" }), {
      private_key_stored: false,
    }),
    [KEY_MISSING],
  )
  check(
    "machine private_key_jwt, key stored",
    keyringPlan(machine({ oauthClientAuthMethod: "private_key_jwt" }), {
      private_key_stored: true,
    }),
    [KEY_STORED],
  )

  // Plan: jwt-bearer needs the signing key, plus a secret only with a secret method.
  check("jwt-bearer public client needs only the signing key", keyringPlan(jwtBearer()), [
    KEY_ENTER,
  ])
  check(
    "jwt-bearer public client, key absent",
    keyringPlan(jwtBearer(), { private_key_stored: false }),
    [KEY_MISSING],
  )
  check(
    "jwt-bearer secret method needs both",
    keyringPlan(jwtBearer({ oauthClientAuthMethod: "client_secret_post" }), {
      private_key_stored: true,
      client_secret_stored: false,
    }),
    [KEY_STORED, SECRET_MISSING],
  )

  // An edit that moves the keyring slot detaches the stored value.
  check(
    "slot keyed by URL, identity, scopes, and grant members",
    ["url", "oauthStrategy", "oauthClientId", "oauthClientMetadataUrl", "oauthScopes"].map((key) =>
      movesKeyringSlot(prereg(), prereg({ [key]: `${key}-edited` })),
    ),
    [true, true, true, true, true],
  )
  check(
    "resource edit moves the slot",
    movesKeyringSlot(prereg(), prereg({ oauthAdvanced: { resource: "https://api.example" } })),
    true,
  )
  check(
    "unrelated edits keep the slot",
    movesKeyringSlot(
      prereg(),
      prereg({
        oauthClientSecret: "x",
        oauthClearClientSecret: true,
        headersText: "X-Trace: 1",
        description: "renamed",
      }),
    ),
    false,
  )
  check(
    "scope order and spacing keep the slot",
    movesKeyringSlot(
      prereg({ oauthScopes: "read write" }),
      prereg({ oauthScopes: " write   read " }),
    ),
    false,
  )
  check(
    "detached stored value is a warning, not 'stored'",
    keyringPlan(prereg({ oauthClientAuthMethod: "client_secret_basic" }), {
      client_secret_stored: true,
      detached: true,
    }),
    ["warning:authPlanKeyringDetached:authPlanKeyringNameClientSecret"],
  )

  // Next step for an authentication failure: keyed by the class of the
  // failure the backend keeps (the HTTP status and RFC 6749 §5.2 code of a
  // token request, or one wording per error class), never by provider text.
  // Every message here is the Rust `AuthError` wording itself, read from
  // `src/auth/models.rs` and rendered with sample values, so a reworded
  // backend message fails this check instead of silently dropping the hint.
  const models = readFileSync(
    resolve(import.meta.dirname, "../../../src/auth/models.rs"),
    "utf8",
  )
  const rustMessages = [...models.matchAll(/#\[error\("([^"]*)"/g)].map((match) => match[1])
  const rustMessage = (fragment, { status = "401", code = "invalid_client" } = {}) => {
    const literal = rustMessages.find((message) => message.includes(fragment))
    check(`Rust message exists: ${fragment}`, Boolean(literal), true)
    return (literal ?? "")
      .replaceAll("{operation}", "token request")
      .replaceAll("{kind}", "keyring")
      .replaceAll("{status}", status)
      .replaceAll("{}", code ?? "(no OAuth error code)")
  }
  const tokenRequest = "token request failed: HTTP {status} {}"
  const hints = [
    ["invalid_client", rustMessage(tokenRequest), "authFailureHintInvalidClient"],
    [
      "unauthorized_client",
      rustMessage(tokenRequest, { code: "unauthorized_client" }),
      "authFailureHintInvalidClient",
    ],
    [
      "invalid_grant",
      rustMessage(tokenRequest, { status: "400", code: "invalid_grant" }),
      "authFailureHintInvalidGrant",
    ],
    [
      "invalid_scope",
      rustMessage(tokenRequest, { status: "400", code: "invalid_scope" }),
      "authFailureHintInvalidScope",
    ],
    [
      "unsupported_grant_type",
      rustMessage(tokenRequest, { status: "400", code: "unsupported_grant_type" }),
      "authFailureHintUnsupportedGrant",
    ],
    [
      "no token endpoint",
      rustMessage(tokenRequest, { status: "404", code: null }),
      "authFailureHintNoTokenEndpoint",
    ],
    [
      "missing keyring value",
      rustMessage("client credentials are not available"),
      "authFailureHintMissingCredential",
    ],
    [
      "unusable keyring",
      rustMessage("secure credential storage is unavailable"),
      "authFailureHintSecureStorage",
    ],
    [
      "revoked grant",
      rustMessage("token refresh failed"),
      "authFailureHintRefreshFailed",
    ],
    [
      "provider outage",
      rustMessage("authentication provider operation failed"),
      "authFailureHintProviderFailed",
    ],
    [
      "foreign callback",
      rustMessage("authorization callback was rejected"),
      "authFailureHintCallbackRejected",
    ],
    [
      "login cannot start",
      rustMessage("authorization cannot start"),
      "authFailureHintStartFailed",
    ],
    [
      "unreadable grant",
      rustMessage("stored authentication data is invalid"),
      "authFailureHintStoredDataInvalid",
    ],
  ]
  for (const [name, message, key] of hints) {
    check(name, authFailureHintKey(message), key)
  }
  check(
    "server error is not a rejection",
    authFailureHintKey(rustMessage(tokenRequest, { status: "500", code: "server_error" })),
    null,
  )
  check("unrelated failure gets no hint", authFailureHintKey("connection refused"), null)
  check(
    "every hint is translated",
    hints
      .map(([, , key]) => [key])
      .filter(([key]) => !dictionaries.en[key] || !dictionaries.zh[key]),
    [],
  )

  // Which failures bring up the auth panel.
  const failure = (code) => ({
    state: { failure: { code, message: "", phase: "start", retryable: false, since: 0 } },
  })
  check(
    "auth failures show the panel",
    [
      "connection_auth_required",
      "connection_scope",
      "auth_failed",
      "oauth_provider_failed",
      "secure_storage_unavailable",
    ].map((code) => isAuthFailure(failure(code))),
    [true, true, true, true, true],
  )
  check(
    "other failures do not",
    ["connection_refused", "config_invalid", "internal"].map((code) =>
      isAuthFailure({ ...failure(code), effective_config: {} }),
    ),
    [false, false, false],
  )
  check(
    "an unusable grant config shows the panel",
    isAuthFailure({
      ...failure("config_invalid"),
      effective_config: { auth: { type: "oauth_client_credentials" } },
    }),
    true,
  )
  check(
    "no failure, no panel",
    isAuthFailure({ state: { failure: null }, effective_config: { auth: {} } }),
    false,
  )

  // Grants without keyring values.
  check(
    "bearer uses no keyring value",
    usesKeyring({ ...DEFAULT_SERVICE_CONFIG_FIELDS, authMethod: "bearer", oauthClientSecret: "x" }),
    { secret: false, privateKey: false },
  )

  // Config round trip: client authentication per grant.
  const fromConfig = (auth, authMethod) =>
    configToFields({
      transport: "streamable-http",
      url: "https://example.com/mcp",
      auth,
      auth_method: authMethod,
    })
  const machineFields = fromConfig(
    {
      type: "oauth_client_credentials",
      client_id: "svc",
      client_auth_method: "private_key_jwt",
      jwt_signing_algorithm: "es256",
    },
    "client_credentials",
  )
  check("private_key_jwt loads", machineFields.oauthClientAuthMethod, "private_key_jwt")
  check("private_key_jwt round-trips with its algorithm", fieldsToConfig(machineFields).auth, {
    type: "oauth_client_credentials",
    client_id: "svc",
    client_auth_method: "private_key_jwt",
    jwt_signing_algorithm: "es256",
  })
  check(
    "machine default is client_secret_post",
    fromConfig({ type: "oauth_client_credentials", client_id: "svc" }, "client_credentials")
      .oauthClientAuthMethod,
    "client_secret_post",
  )
  // Key order of the rebuilt grant is irrelevant: compare member by member.
  const sorted = (value) => JSON.stringify(value, Object.keys(value).sort())
  const jwtBearerConfig = {
    type: "oauth_jwt_bearer",
    client_id: "app",
    subject: "user@example.com",
    token_endpoint: "https://auth.example/token",
    client_auth_method: "client_secret_basic",
    issuer: "app",
  }
  check(
    "jwt-bearer secret method round-trips",
    sorted(
      fieldsToConfig({
        ...jwtBearer(),
        oauthClientAuthMethod: "client_secret_basic",
        oauthJwtBearer: jwtBearerConfig,
      }).auth,
    ),
    sorted(jwtBearerConfig),
  )
  check(
    "jwt-bearer public client omits client_auth_method",
    fieldsToConfig(jwtBearer()).auth.client_auth_method,
    undefined,
  )
  check(
    "public client selection drops a configured secret method",
    fieldsToConfig(
      jwtBearer({
        oauthJwtBearer: { type: "oauth_jwt_bearer", client_auth_method: "client_secret_post" },
      }),
    ).auth.client_auth_method,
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
    JSON.stringify(
      fieldsToConfig(
        machine({
          oauthClientSecret: "s3cret",
          oauthPrivateKey: "PEM",
          oauthClearClientSecret: true,
        }),
      ),
    ),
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
