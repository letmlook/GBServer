# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Build & Test Commands

```bash
# Backend (default database feature is SQLite; switch via --features)
cargo build
cargo build --release
cargo run
cargo run --release
cargo test
cargo fmt
cargo clippy --all-targets --all-features

# Run focused Rust tests (registered [[test]] targets in Cargo.toml)
cargo test <test_name>
cargo test --lib <test_name>
cargo test --test sqlite_compat          # main DB layer test suite (memory SQLite)
cargo test --test device_simulator_test  # SIP message format + heartbeat scenarios
cargo test --test state_store_two_node   # cross-node state consistency
cargo test --test jt1078_e2e_test        # JT1078 command/response lifecycle

# The three DB drivers are compiled into ONE binary (default = sqlite + mysql + postgres).
# Switching databases = change `[database] url` in config/application.toml (or override
# with GBSERVER__DATABASE__URL) and RESTART. There is no per-dialect build any more:
# `cargo build --no-default-features --features postgres` now FAILS on purpose
# (see the `compile_error!` guard in src/db/mod.rs).
cargo build --release
GBSERVER__DATABASE__URL='postgres://postgres:postgrespw@127.0.0.1:5432/gbserver' ./target/release/gbserver

# Real-DB regression tests (need a local PostgreSQL / MySQL running)
export TEST_POSTGRES_URL='postgres://postgres:postgrespw@127.0.0.1:5432/gbserver'
export TEST_MYSQL_URL='mysql://root:rootpw@127.0.0.1:3306/gbserver'
cargo test --locked --test postgres_jt1078 --test postgres_device_lookup -- --ignored

# One binary, three live databases (sqlite / postgres / mysql) in one shot
bash scripts/dialect_smoke_all.sh

# Local services used by the default config
docker compose up -d          # PostgreSQL + Redis + ZLMediaKit（ZLM 用 host 网络）
docker compose -f docker-compose.yml -f docker-compose.mac.yml up -d   # macOS/Windows 用这条
docker compose ps
docker compose down           # keeps volumes
```

```bash
# Frontend (Vue 3 + Element Plus + Vite + TypeScript, under web/)
cd web && npm install
cd web && npm run dev           # dev server on :9528, proxies /dev-api to :18080
cd web && npm run build         # type-check (vue-tsc) + production build to web/dist
cd web && npm run build:no-check  # production build without vue-tsc
cd web && npm run lint
```

```bash
# End-to-end UI tests (Playwright; needs backend :18080 + frontend dev :9528 running)
cd e2e && npx playwright test
```

PowerShell helpers are available on Windows from the repository root: `scripts/build.ps1` builds frontend + backend, `scripts/build-and-run.ps1` builds then runs, and `scripts/run.ps1` runs an existing release binary.

Configuration loads from `config/application.toml` plus environment overrides using the `GBSERVER__SECTION__KEY` form (double underscore separator). The app must be run from the repository root so config files and `web/dist` resolve correctly. The README documents the default admin account (`admin` / `admin`) and first-time SQL import commands if schema auto-init is not sufficient.

## Architecture

This repository is the **GBServer** — a Rust-based GB/T 28181 video platform. The frontend in `web/` is Vue 3 + Element Plus + Vite + TypeScript (migrated from the old Vue 2 app, which has since been deleted from the repo and survives only in git history). The backend uses Axum/Tower, SQLx, JWT/API-key auth, GB28181 SIP signaling, ZLMediaKit integration, optional Redis caching, platform cascade registration, record scheduling, and JT1078 vehicle terminal support.

### Startup flow (`src/lib.rs` → `run()`)

1. Load config, create a SQLx pool, and ensure required tables. If the core tables (`gb_device`, `gb_log`) are missing, startup initializes the schema from the matching `database/init-*.sql` (`include_str!`, chosen by the pool's runtime dialect). PostgreSQL / MySQL replay only what is safe to repeat — `CREATE TABLE / INDEX`, comments, seeds into empty tables, never `DROP` / `ALTER` — through `src/db/schema_init.rs`, and a failing statement fails startup.
2. Create the SIP server when `sip.enabled` is true, wiring it to DB state and WebSocket state.
3. Initialize configured ZLM clients, sync media-server rows into the DB, and start the ZLM health-check loop.
4. Initialize optional Redis, playback/download managers, and shared `AppState`.
5. Spawn background loops for SIP routing, cascade platform registration, record-plan scheduling, and JT1078.
6. Build the Axum router and serve HTTP on `server.port` (default README examples use `18080`).

### Main backend layers

```
handlers/ ──→ db/ ──→ SQLx (SQLite by default; MySQL/PostgreSQL behind feature flag)
    │
    ├──→ sip/      GB28181 SIP transport, parser/core, device registry, INVITE/catalog/PTZ/SDP logic
    ├──→ zlm/      ZLMediaKit HTTP client, hook receiver, health checker, address building
    ├──→ jt1078/   JT808/JT1078 UDP server, frame parsing, sessions, retransmit tracking
    ├──→ cascade/  upstream platform SIP REGISTER maintenance
    └──→ scheduler/ record-plan background scheduling
```

- `router.rs` is the central route map. Public routes include login, health, metrics, ZLM hooks, and selected frontend/static routes; most `/api/...` routes are wrapped by `auth_middleware`.
- `handlers/` should stay thin: extract Axum params/state, call `db::` or protocol/service modules, and return `ApiResult<T>` or `AppError`. Several `stub.rs` / `device_stub.rs` endpoints intentionally return empty compatibility responses for frontend/API parity.
- `db/` uses one module per table/domain. Functions are free functions over `&db::Pool` (a runtime-polymorphic enum over the three native pools); structs typically derive `sqlx::FromRow`. **Dialect-specific SQL is dispatched at RUNTIME, keyed on the pool's own type** (`pool.dialect()` / `pool.sql()`) — NOT on the process-global `dialect::current()`, and NOT via `#[cfg(feature = ...)]` (three features are always on together; the `compile_error!` in `src/db/mod.rs` enforces it).
- `sip/core/` contains low-level SIP message/header/method/status parsing and transaction/dialog primitives. `sip/transport/` owns UDP/TCP networking. `sip/gb28181/` contains application-level device registration, catalog subscription, live/playback/talk INVITE sessions, PTZ, SDP, SSRC, NAT handling, and reconnect behavior.
- `zlm/` wraps ZLMediaKit HTTP APIs and webhook handling. `AppState::get_zlm_client_auto()` selects the least-loaded node, preferring Redis stream counters and falling back to live ZLM API counts.
- `jt1078/` handles vehicle protocol networking and session state. Config supports timeout/retransmit settings and optional hook notification for missing sequence ranges.
- `web/` is a Vue 3 + Element Plus + Vite + TypeScript SPA. In development, `web/vite.config.ts` proxies `/dev-api` and `/static/snap` to the backend at `127.0.0.1:18080`; production assets are served from `web/dist` when `static_dir` is configured. API calls go through the typed modules in `web/src/api/` and the axios wrapper in `web/src/utils/request.ts` (adds the `access-token` header, treats `code !== 0` as failure).

### Cross-cutting conventions

All normal API responses use `ApiResult<T>` with the standard shape `{ code: 0, msg: "成功", data: ... }`. Handlers generally return `Result<Json<ApiResult<T>>, AppError>` so `?` converts DB/business failures into JSON error responses.

Authentication accepts JWT via `access-token` or `Authorization: Bearer ...`, then falls back to API keys via `X-API-Key` or `apiKey`. Authenticated requests write audit logs asynchronously. Public route exclusions and the protected ZLM proxy are configured in `router.rs` / `auth.rs`.

SDP generation is split by use case (`play_sdp`, `playback_sdp`, `download_sdp`, `talk_sdp`, `broadcast_sdp`). NAT address rewriting is handled in `sip/gb28181/nat_helper.rs` based on configured SDP/stream IPs.

### Local verification: prefer debug build over `--release`

Use the debug build (`cargo build`) for any local compile-and-verify cycle. It's 4-5x faster (~2-3 min vs ~10-12 min) and gives identical functional results. Only switch to `cargo build --release` when producing a release artifact (tagged deploy, production image, performance benchmark).

```bash
# Default for local dev / agent verification:
cargo build              # → target/debug/gbserver

# Run after debug build:
NO_PROXY=localhost,127.0.0.1,::1 ./target/debug/gbserver

# Only for release artifacts:
cargo build --release    # → target/release/gbserver
```

The frontend (`npm run build`) is already fast enough (~17s) that debug/release distinction doesn't apply.
