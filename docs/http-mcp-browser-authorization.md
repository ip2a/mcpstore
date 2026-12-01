# HTTP MCP browser authorization

## Responsibility boundary

| Owner | Responsibility |
| --- | --- |
| Core / embedded Rust SDK | Classify the HTTP challenge separately from network failure. Keep discovery, explicit registration policy, PKCE, issuer/state validation, token exchange, keyring storage and refresh in one implementation. Connecting does not authorize a new application. |
| Daemon HTTP API | Bind the configured loopback redirect **before** returning an authorization URL. Concurrent callers using the same registered redirect URI share a socket; the OAuth state, not the most recently clicked service, selects the pending flow. An unrelated process occupying the port is an explicit start error. |
| Web panel / desktop | Present the need for credentials and start login only after user intent. Show a preparing message on web; desktop opens the system browser. Display start failures inline, and offer reopening the current authorization URL without issuing another registration. The app never exchanges the authorization code itself. |
| Embedded Python host | Configure the registered redirect and arrange to receive it before calling `begin_authorization`. Open the returned `authorization_url` in the user's browser. Give the full redirect URL to `complete_authorization` on the same instance, then call `connect`. The binding neither opens a browser nor runs a callback server. |
| Browser / provider | Authenticate the user and redirect. Receiving the HTTP redirect alone is not proof that OAuth succeeded: the success page follows token exchange; connecting to MCP is a separate step. |

A loopback redirect goes to the **browser's machine**. In this API the listener lives on the daemon's machine, not the panel. For a remote daemon use a local port forward for the exact registered callback port; do not publish the callback listener on the network. Reopening the panel does not create a new account. Do not post authorization URLs, callback URLs, codes, state or token responses in support tickets.

## Comparison: FastMCP as a client

Reference: [`fastmcp-slim` 4.2.6 on PyPI](https://pypi.org/project/fastmcp-slim/4.2.6/), `fastmcp/client/auth/oauth.py` (`OAuth._bind`, `redirect_handler`, `callback_handler`, `TokenStorageAdapter`). This is client-side code, not FastMCP's provider/server middleware.

FastMCP delegates the protocol flow to the Python MCP SDK, hands the authorization URL to `webbrowser.open`, and runs a timeout-bounded callback server. By default it chooses an available callback port; callers can supply a fixed one. Client metadata and user tokens have distinct storage operations. An in-memory default does not survive restart. The callback result is delivered to the SDK; opening a browser is not successful authorization.

MCPStore retains a configured redirect rather than choosing a new port on conflict: existing pre-registered clients and registrations may require an exact redirect URI. Sharing that URI preserves registrations, does not change the database or silently change OAuth client identity. Token storage stays in the existing keyring, not in web local storage. The panel's reopen link is transient, isolated to its selected daemon, service and scope.

## Verification and diagnostics

- Connect a URL-only HTTP service that returns `401` plus a Bearer challenge on `initialize`. The card must offer a browser login without claiming a successful connection. An explicit static credential instead needs correction.
- Start two services on the same redirect URI. Complete their callbacks in reverse order. An unknown state should be rejected without consuming either flow.
- If `/auth/start` fails, inspect the inline error and daemon log; no authorization page exists for a failed start. Management request telemetry records method, path and outcome, not the OAuth request body. Do not enable raw token or callback logging to diagnose a blank window.
- Deny a request, let one expire, or have the test provider reject the token exchange: the browser must not claim authorization was completed. Start a fresh login after a terminal failure.
