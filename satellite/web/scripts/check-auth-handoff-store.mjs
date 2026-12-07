// Runnable check for the durable auth handoff store:
//   node scripts/check-auth-handoff-store.mjs
// Covers the behavior the React panel relies on: stable snapshots for
// useSyncExternalStore, URL persistence across "remounts" (fresh reads),
// durable error alongside a stored URL, and listener notifications.
import {
  authHandoffKey,
  clearAuthHandoff,
  clearAuthHandoffError,
  getAuthHandoff,
  setAuthHandoffError,
  setAuthHandoffUrl,
  subscribeAuthHandoff,
} from "../src/lib/auth-handoff-store.ts"

let failed = 0
function assert(condition, message) {
  if (!condition) {
    console.error(`FAIL ${message}`)
    failed += 1
  }
}

// Key: stable per service identity, distinct across names/scopes.
const address = { service_name: "docs", scope: { type: "store" } }
const keyA = authHandoffKey(address, "local")
const keyA2 = authHandoffKey(address, "local")
assert(keyA !== authHandoffKey(address, "remote"), "same name on another host is isolated")
const keyB = authHandoffKey({ service_name: "docs", scope: { type: "agent", agent_id: "a1" } })
const keyC = authHandoffKey({ service_name: "other", scope: { type: "store" } })
assert(keyA === keyA2, "same service+scope maps to the same key")
assert(keyA !== keyB && keyA !== keyC, "different services map to different keys")

// Empty snapshot is stable across reads (useSyncExternalStore requirement).
const empty1 = getAuthHandoff(keyA)
const empty2 = getAuthHandoff(keyA)
assert(empty1 === empty2, "empty snapshot reference is stable")

// Subscription notifications.
let notifications = 0
const unsubscribe = subscribeAuthHandoff(() => {
  notifications += 1
})

// Simulate unmount/remount: every read goes through getAuthHandoff fresh.
setAuthHandoffUrl(keyA, "https://auth.example.com/authorize?client_id=1")
assert(notifications === 1, "URL write notifies listeners")
const urlEntry = getAuthHandoff(keyA)
assert(urlEntry.url === "https://auth.example.com/authorize?client_id=1", "URL survives remount")
assert(urlEntry.error === null, "URL write clears a previous error")

// Durable error does not wipe the stored URL (400 after a handoff).
setAuthHandoffError(keyA, "400: dynamic registration rejected")
const errorEntry = getAuthHandoff(keyA)
assert(errorEntry.url !== null, "error keeps the stored URL")
assert(errorEntry.error === "400: dynamic registration rejected", "error is stored")

clearAuthHandoffError(keyA)
assert(getAuthHandoff(keyA).error === null, "clearAuthHandoffError removes only the error")
assert(getAuthHandoff(keyA).url !== null, "clearAuthHandoffError keeps the URL")

// Isolation between services.
assert(getAuthHandoff(keyB).url === null, "other scope key is unaffected")

// clearAuthHandoff on a missing key stays silent.
const before = notifications
clearAuthHandoff(keyC)
assert(notifications === before, "clearing an absent key does not notify")

// URL write overwrites a previous handoff.
setAuthHandoffUrl(keyA, "https://auth.example.com/authorize?client_id=2")
assert(
  getAuthHandoff(keyA).url === "https://auth.example.com/authorize?client_id=2",
  "URL overwrite",
)

clearAuthHandoff(keyA)
assert(
  getAuthHandoff(keyA).url === null && getAuthHandoff(keyA).error === null,
  "clearAuthHandoff resets",
)

unsubscribe()
const afterUnsub = notifications
setAuthHandoffUrl(keyA, "https://after.example/authorize")
assert(notifications === afterUnsub, "unsubscribed listener is not notified")
clearAuthHandoff(keyA)

if (failed > 0) {
  console.error(`${failed} check(s) failed`)
  process.exit(1)
}
console.log("ok: auth handoff store checks pass")
