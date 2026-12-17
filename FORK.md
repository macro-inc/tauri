# Macro fork

Rebased onto upstream `dev` at `2d5c0157` (Tauri 2.11.5).
The original fork head is preserved by `macro-fork-before-upstream-rebase`
(`95a7521b`); the old feature branches are unchanged. The retained net changes
were consolidated before rebasing with `jj`.

## Remaining changes

- **Public protocol delegation:** upstream still keeps `tauri::protocol` private.
  Macro's bundle handler delegates to `tauri::protocol::tauri::get`. Preserve
  that entry point accepting an application handle and a borrowed origin.
  Internally it uses upstream's shared `AppManager` context.
- **Mobile dev proxy safeguards:** upstream #15220 implements asynchronous
  loading and a shared HTTP client. Retain the fork's six-request concurrency
  limit, six idle connections per host, 60-second response timeout, and error
  source-chain diagnostics. As before, the timeout starts after acquiring a
  concurrency permit; it does not bound queue waiting time.
  Keep upstream's short cache lock sections and request-body handling rather
  than the old async implementation.
- **IPC request parsing off the iOS main thread:** WKWebView starts
  custom-scheme tasks on the main thread, where `ipc::protocol::get` parsed the
  whole JSON body (about 100 ms for a 32 MB body at Mac speed) before
  dispatching it. On iOS the handler now sends each POST to a serial
  `tauri-ipc` worker thread (one per webview), which parses it and then queues
  its dispatch (`Webview::on_message`) on the GCD main queue, so commands still
  reach their handlers on the main thread, in arrival order. The GCD main queue
  runs in every run loop mode; `run_on_main_thread` does not, since tao's iOS
  event loop handles its tasks only in the default mode, so commands queued
  there waited for any scroll to stop. Dispatching on the worker instead would
  hold the plugin store lock off the main thread, which the main thread takes
  for every event: a synchronous plugin command that waits for the main thread
  would deadlock. A worker-handled request that is dropped unanswered (a panic,
  a closed webview, a refused invoke key) gets a 500 so the page's fetch fails
  instead of hanging. Other platforms keep handling requests inline.
- **Bundler test serialization:** retain serialization of tests that mutate the
  GitHub mirror environment variable; upstream still mutates it in parallel.
- **Development setup:** retain the Nix flake, editor configuration, and ignore
  rules. `.cargo/config.toml` still defaults to Android; pass an explicit target
  for host checks.

## Removed change and downstream follow-up

The old `Event::Resumed -> RunEvent::Resumed` patch is removed. Tao 0.37 no
longer has that top-level event. Upstream now forwards mobile lifecycle events
as `WindowEvent::Resumed` (initially introduced by #15199).

Before adopting this fork revision, Macro must switch its lifecycle handler
from `RunEvent::Resumed` to `RunEvent::WindowEvent` containing
`WindowEvent::Resumed`, gated to mobile. Macro's dependency pins and lockfile
must also be updated. This rebase does not modify Macro or publish the fork.

## Verification

Passed on `aarch64-apple-darwin`:

- `cargo check -p tauri --target aarch64-apple-darwin`
- `cargo check -p tauri --features custom-protocol,protocol-asset,isolation --target aarch64-apple-darwin`
- Formatting check for the modified protocol handler.
- `cargo test -p tauri --lib --target aarch64-apple-darwin`
  (61 tests, including two new regression tests for public delegation, assets,
  request hooks, errors, and CORS)
- `cargo test -p tauri-bundler --lib utils::http_utils::tests --target aarch64-apple-darwin`
  (three tests)

The iOS compile check was attempted but blocked: the installed Rust toolchain
lacks the `aarch64-apple-ios` standard library (`E0463`). The mobile-only proxy
safeguards therefore still need a mobile compile check.

Mobile device behavior has not been exercised. In particular, verify resume
handling in Macro and dev-server loading under concurrency on Android/iOS
before release.
