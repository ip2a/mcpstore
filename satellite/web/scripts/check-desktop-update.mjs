import assert from "node:assert/strict"
import { createRequire } from "node:module"
import { pathToFileURL } from "node:url"

const WEB = pathToFileURL(`${import.meta.dirname}/..`).href
const { createJiti } = createRequire(`${WEB}/package.json`)("jiti")
const jiti = createJiti(pathToFileURL(`${WEB}/package.json`).href, {
  alias: { "@": `${WEB}/src` },
  jsx: true,
})
const {
  canCancelDownload,
  updateDownloadPercent,
  updateFailureFromUnknown,
  updatePrimaryAction,
  updateRetryAction,
} = await jiti.import(`${WEB}/src/features/settings/desktop-update.tsx`)

function snapshot(phase, overrides = {}) {
  return {
    revision: 1,
    phase,
    current: "2.3.3",
    release: {
      version: "2.4.0",
      notesZh: [],
      notesEn: [],
      publishedAt: null,
    },
    received: 0,
    total: null,
    preferences: { autoCheck: true, autoDownload: false },
    dismissedVersion: null,
    lastAttemptMs: null,
    lastSuccessMs: null,
    error: null,
    pendingTarget: null,
    panelVersion: null,
    daemonVersion: null,
    ...overrides,
  }
}

assert.deepEqual(updatePrimaryAction(snapshot("idle")), { kind: "check" })
assert.deepEqual(updatePrimaryAction(snapshot("latest")), { kind: "check" })
assert.deepEqual(updatePrimaryAction(snapshot("available")), {
  kind: "download",
  version: "2.4.0",
})
assert.deepEqual(updatePrimaryAction(snapshot("failed", { error: "download" })), {
  kind: "check",
})
assert.deepEqual(updatePrimaryAction(snapshot("ready", { error: "offline" })), {
  kind: "install",
  version: "2.4.0",
})
assert.equal(updatePrimaryAction(snapshot("downloading")), null)
assert.equal(updatePrimaryAction(snapshot("installing")), null)

assert.deepEqual(updateRetryAction(snapshot("failed", { retry: "download" })), {
  kind: "download",
  version: "2.4.0",
})
assert.deepEqual(updateRetryAction(snapshot("failed", { retry: "install" })), {
  kind: "install",
  version: "2.4.0",
})
assert.equal(updateRetryAction(snapshot("failed")), null)
assert.equal(updateRetryAction(snapshot("failed", { retry: null })), null)
assert.equal(updateRetryAction(snapshot("failed", { retry: "other" })), null)
assert.equal(updateRetryAction(snapshot("failed", { retry: "download", release: null })), null)

assert.equal(canCancelDownload(snapshot("downloading")), true)
assert.equal(canCancelDownload(snapshot("downloading", { verifying: true })), true)
assert.equal(canCancelDownload(snapshot("ready")), false)
assert.equal(canCancelDownload(snapshot("failed")), false)
assert.equal(canCancelDownload(snapshot("installing")), false)

assert.equal(updateDownloadPercent(snapshot("downloading")), null)
assert.equal(updateDownloadPercent(snapshot("downloading", { received: 50, total: 200 })), 25)
assert.equal(updateDownloadPercent(snapshot("downloading", { received: 500, total: 200 })), 100)

assert.equal(updateFailureFromUnknown("INCOMPLETE"), "incomplete")
assert.equal(updateFailureFromUnknown('"mismatch"'), "mismatch")
assert.equal(updateFailureFromUnknown(new Error("unrecognized")), "backend")

console.log("Desktop update lifecycle checks passed")
