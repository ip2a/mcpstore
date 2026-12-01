// Runnable check for the auth browser-handoff URL validator:
//   node scripts/check-safe-auth-url.mjs
// Exits non-zero if any case regresses.
import { isSafeAuthUrl } from "../src/lib/safe-auth-url.ts"

const allowed = [
  "https://auth.example.com/authorize?client_id=abc&redirect_uri=x",
  "https://accounts.google.com/o/oauth2/v2/auth",
  "http://127.0.0.1:8765/authorize",
  "http://localhost/authorize",
  "http://localhost:1828/auth",
  "http://[::1]:9000/authorize",
]

const denied = [
  "javascript:alert(document.cookie)",
  "data:text/html,<script>alert(1)</script>",
  "file:///etc/passwd",
  "ftp://auth.example.com/authorize",
  "http://192.168.1.10:8080/authorize", // plain http off loopback
  "http://auth.internal.example/authorize", // plain http, remote host
  "chrome://settings",
  "about:blank",
  "",
  "not a url",
]

let failed = 0
for (const url of allowed) {
  if (!isSafeAuthUrl(url)) {
    console.error(`FAIL expected allowed: ${JSON.stringify(url)}`)
    failed += 1
  }
}
for (const url of denied) {
  if (isSafeAuthUrl(url)) {
    console.error(`FAIL expected denied: ${JSON.stringify(url)}`)
    failed += 1
  }
}

if (failed > 0) {
  console.error(`${failed} check(s) failed`)
  process.exit(1)
}
console.log(`ok: ${allowed.length} allowed + ${denied.length} denied cases pass`)
