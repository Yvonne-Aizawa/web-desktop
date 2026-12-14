//! Minimal axum backend for the web desktop.
//!
//! Three jobs:
//!   1. Serve the JSON API defined in the `shared` crate.
//!   2. Serve the `trunk` output directory (`client/dist`) in single-port mode.
//!   3. Expose one directory on this machine to the Files app, fenced inside a
//!      single root (see [`fs`]).
//!
//! During development you normally run `trunk serve` (port 8081) with its proxy
//! pointed here (port 8080) and let trunk own the frontend.
//!
//! Configuration is read from the environment, and a `.env` file is loaded first if
//! there is one, so nothing has to be exported by hand. Values already in the
//! environment win over the file, and the file is searched for in the working
//! directory and its parents (so running from the workspace root finds the same one
//! `cargo run` does).
//!
//!   WEB_DESKTOP_PASSWORD_HASH
//!                     bcrypt hash of the password every visit must type. Unset means
//!                     no login at all, which is the default. Generate one with
//!                     `cargo xtask hash-password`.
//!   WEB_DESKTOP_SECRET
//!                     the key session cookies are signed with. Unset means a random
//!                     key each start, so sessions end when the server does.
//!   WEB_DESKTOP_SESSION_DAYS
//!                     how long a signed-in browser stays signed in, default 7
//!   WEB_DESKTOP_ADDR  listen address, default 127.0.0.1:8080
//!   WEB_DESKTOP_ROOT  directory the file browser may read, default ~/web-desktop
//!   WEB_DESKTOP_FS    set to `off` to disable the filesystem API entirely
//!   WEB_DESKTOP_FS_READONLY
//!                     comma-separated paths inside the root that stay read-only
//!                     however writable the rest is, e.g. `Lumina,archive`
//!   WEB_DESKTOP_FS_WRITE
//!                     `on`/`off` for the write endpoints. Default: on for the
//!                     sandbox this server creates itself, off for a root chosen
//!                     with WEB_DESKTOP_ROOT, so pointing it at real work stays
//!                     read-only until you say otherwise.
//!   WEB_DESKTOP_DIST  path to the built client bundle
//!   WEB_DESKTOP_APPS  directory of served app bundles, default ./apps
//!   WEB_DESKTOP_PROXY_HOSTS
//!                     hosts the outbound proxy may reach, comma separated. Unset
//!                     means no proxying at all.
//!   WEB_DESKTOP_PROXY_ALLOW_PRIVATE
//!                     `on` to let the proxy reach private and loopback addresses
//!   WEB_DESKTOP_AI_URL
//!                     base URL of an OpenAI-compatible provider, e.g.
//!                     `https://api.openai.com/v1`. Unset means the AI gateway is
//!                     off.
//!   WEB_DESKTOP_AI_KEY  the provider's key. Read here, never logged, never sent to
//!                     the browser.
//!   WEB_DESKTOP_AI_MODEL
//!                     the model a request gets when it names none
//!   WEB_DESKTOP_AI_MODELS
//!                     comma-separated models an app may ask for. Defaults to just
//!                     WEB_DESKTOP_AI_MODEL.
//!   WEB_DESKTOP_IMAGE_URL
//!                     base URL of an OpenAI-compatible image provider, e.g.
//!                     `https://api.melious.ai/v1`. Unset means the image gateway is
//!                     off. Configured separately from WEB_DESKTOP_AI_URL, so chat and
//!                     images can be different services.
//!   WEB_DESKTOP_IMAGE_KEY
//!                     the image provider's key. Read here, never logged, never sent
//!                     to the browser.
//!   WEB_DESKTOP_IMAGE_MODEL
//!                     the image model a request gets when it names none
//!   WEB_DESKTOP_IMAGE_MODELS
//!                     comma-separated image models an app may ask for. Defaults to
//!                     just WEB_DESKTOP_IMAGE_MODEL.
//!   WEB_DESKTOP_IMAGE_SIZES
//!                     comma-separated `WxH` sizes an app may ask for. Defaults to the
//!                     provider's documented set.

mod ai;
mod chatgpt;
mod apps;
mod auth;
mod fs;
mod images;
mod provider;
mod proxy;

use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Instant};

use axum::{
    Json, Router,
    extract::{Request, State},
    http::{HeaderValue, header},
    middleware::{self, Next},
    response::Response,
    routing::{get, post},
};
use shared::{API_CATALOG, API_HEALTH, Catalog, Health, default_catalog};
use shared::{API_LOGIN, API_LOGOUT, API_SESSION};
use tower_http::{compression::CompressionLayer, services::ServeDir, trace::TraceLayer};
use tracing_subscriber::{EnvFilter, layer::SubscriberExt, util::SubscriberInitExt};

use crate::fs::FsRoot;

#[derive(Debug)]
pub struct AppState {
    started: Instant,
    /// Compiled-in apps and the rest of the bootstrap payload. Served apps are
    /// merged in per request, so rebuilding one does not need a server restart.
    catalog: Catalog,
    /// Directory of served app bundles; `None` when there is nothing to serve.
    apps_dir: Option<PathBuf>,
    /// Outbound proxy policy; `None` when it is switched off.
    proxy: Option<proxy::Proxy>,
    /// Chat gateway; `None` when no provider URL is configured.
    ai: Option<ai::Ai>,
    /// Image gateway; `None` when no image provider URL is configured. Separate from
    /// [`Self::ai`] because the two may be different services on different keys.
    images: Option<images::Images>,
    /// Password login; `None` when no password hash is configured.
    auth: Option<auth::Auth>,
    /// `None` when the filesystem API is switched off or its root is unusable.
    fs: Option<FsRoot>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Before anything reads the environment. Only the path is logged: a `.env` may
    // hold an API key.
    match dotenvy::dotenv() {
        Ok(path) => println!("configuration: loaded {}", path.display()),
        Err(err) => println!("configuration: no .env loaded ({err})"),
    }

    tracing_subscriber::registry()
        .with(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "server=info,tower_http=warn".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    let addr: SocketAddr = std::env::var("WEB_DESKTOP_ADDR")
        .unwrap_or_else(|_| "127.0.0.1:8080".to_owned())
        .parse()?;

    let mut catalog = default_catalog();

    let proxy = proxy::Proxy::from_env();
    let proxy = if proxy.info().enabled() {
        tracing::info!(
            "proxy: reachable hosts: {}{}",
            proxy.info().hosts.join(", "),
            if proxy.info().allow_private {
                " (including private addresses)"
            } else {
                ""
            }
        );
        catalog.proxy = proxy.info();
        Some(proxy)
    } else {
        tracing::info!(
            "proxy off: set WEB_DESKTOP_PROXY_HOSTS=api.example.com to let apps fetch from a host"
        );
        None
    };

    // The AI gateway. Like the proxy, it is off until it is pointed somewhere, and the
    // key is never logged: only the provider's base URL and the models on offer are,
    // because both are things an operator needs to see to know it is wired up right.
    let ai = ai::Ai::from_env();
    if let Some(ai) = &ai {
        let info = ai.info();
        tracing::info!(
            "ai: {} (models: {})",
            ai.base_url(),
            if info.models.is_empty() {
                "none configured".to_owned()
            } else {
                info.models.join(", ")
            }
        );
        if !ai.has_key() {
            tracing::warn!(
                "ai: WEB_DESKTOP_AI_KEY is not set; a hosted provider will refuse every request"
            );
        }
        if !info.enabled() {
            tracing::warn!("ai: no model configured; set WEB_DESKTOP_AI_MODEL");
        }
        catalog.ai = info;
    } else {
        tracing::info!(
            "ai off: set WEB_DESKTOP_AI_URL=https://api.openai.com/v1 (and WEB_DESKTOP_AI_KEY) \
             to let apps hold a conversation"
        );
    }

    // The image gateway, configured on its own. Same shape as the chat gateway and the
    // same reason for being here rather than in the app: the key is the server's.
    let images = images::Images::from_env();
    if let Some(images) = &images {
        let info = images.info();
        tracing::info!(
            "images: {} (models: {}; sizes: {})",
            images.base_url(),
            if info.models.is_empty() {
                "none configured".to_owned()
            } else {
                info.models.join(", ")
            },
            info.sizes.join(", ")
        );
        if !images.has_key() {
            tracing::warn!(
                "images: WEB_DESKTOP_IMAGE_KEY is not set; a hosted provider will refuse \
                 every request"
            );
        }
        if !info.enabled() {
            tracing::warn!("images: no model configured; set WEB_DESKTOP_IMAGE_MODEL");
        }
        catalog.images = info;
    } else {
        tracing::info!(
            "images off: set WEB_DESKTOP_IMAGE_URL=https://api.melious.ai/v1 (and \
             WEB_DESKTOP_IMAGE_KEY) to let apps generate images"
        );
    }

    // Password login. Disabled unless a hash is configured, so existing deployments
    // keep working without any change. The hash is bcrypt; a helper command generates it.
    let auth = auth::Auth::from_env();
    if auth.is_some() {
        tracing::info!("auth: password login enabled");
    } else {
        tracing::info!(
            "auth off: set WEB_DESKTOP_PASSWORD_HASH=$(cargo xtask hash-password) to require a login"
        );
    }

    // Served apps are appended to the compiled-in ones. They live under
    // /apps/<id>/<version>/, which is immutable, so the cache policy can treat
    // everything there as content-addressed.
    let apps_dir = std::env::var_os("WEB_DESKTOP_APPS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("apps"));
    let served = apps::scan(&apps_dir);
    if served.is_empty() {
        tracing::info!(
            "no served apps in {} (build one with `cargo xtask build-app crates/apps/<name>`)",
            apps_dir.display()
        );
    } else {
        tracing::info!("{} served app(s) in {}", served.len(), apps_dir.display());
    }

    let fs_root = match init_fs() {
        Ok(Some(root)) => {
            catalog.fs = root.info(true);
            tracing::info!(
                "file browser root: {} ({})",
                catalog.fs.root,
                if catalog.fs.writable {
                    "read-write"
                } else {
                    "read-only"
                }
            );
            Some(root)
        }
        Ok(None) => {
            tracing::info!("file browser disabled by WEB_DESKTOP_FS");
            None
        }
        Err(err) => {
            tracing::error!("file browser disabled: {err}");
            None
        }
    };

    let plan = chatgpt::router(addr, fs_root.as_ref(), &apps_dir, &resolve_dist())?;
    let state = Arc::new(AppState {
        started: Instant::now(),
        catalog,
        apps_dir: apps_dir.is_dir().then_some(apps_dir.clone()),
        proxy,
        ai,
        images,
        fs: fs_root,
        auth,
    });

    // Everything in `protected` needs a session, once one is configured. The login
    // endpoints are deliberately outside it: they are how a session is obtained.
    let protected = Router::new()
        .route(API_HEALTH, get(health))
        .route(API_CATALOG, get(catalog_handler))
        .merge(fs::router())
        .merge(ai::router())
        .merge(plan)
        .merge(images::router())
        // The proxy makes outbound requests on this machine's behalf, so it gets the
        // same cross-site guard the file API has: a random page must not be able to
        // spend the user's network position.
        .route(
            shared::API_PROXY,
            get(proxy::get).route_layer(middleware::from_fn(fs::same_origin)),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_auth,
        ))
        .with_state(state.clone());

    let api = Router::new()
        .route(API_SESSION, get(auth::session))
        .route(API_LOGIN, post(auth::login))
        .route(API_LOGOUT, post(auth::logout))
        .with_state(state.clone())
        .merge(protected);

    // App bundles: plain static files, so `ServeDir` handles ranges, MIME types
    // (it knows .wasm and .js) and path traversal, and picks up precompressed
    // siblings when `cargo xtask precompress apps` has been run over them.
    let app = if apps_dir.is_dir() {
        api.nest_service(
            "/apps",
            ServeDir::new(&apps_dir)
                .precompressed_br()
                .precompressed_gzip(),
        )
    } else {
        api
    };

    let dist = resolve_dist();
    let index = dist.join("index.html");
    let app = if index.is_file() {
        tracing::info!("serving client bundle from {}", dist.display());
        // `precompressed_*` serve the `.br`/`.gz` siblings `cargo xtask
        // precompress` writes, so brotli quality 11 is paid once at build time
        // instead of on every request. Both fall back to the plain file when a
        // sibling is missing, and CompressionLayer covers anything left. Plain
        // `ServeDir` also maps `/` to `index.html`, which is right for an app with
        // no client-side router; with `leptos_router` you would want a history
        // fallback here instead.
        app.fallback_service(
            ServeDir::new(&dist)
                .precompressed_br()
                .precompressed_gzip(),
        )
    } else {
        tracing::warn!(
            "no client bundle at {} - run `cd crates/client && trunk build` (API only for now)",
            dist.display()
        );
        app.route(
            "/",
            get(|| async {
                "web-desktop API is up. The frontend bundle is missing: run `cd crates/client && trunk build`."
            }),
        )
    }
    // The wasm bundle is ~800 KB raw, so compression is the biggest single win for
    // load time. tower-http's default predicate compresses everything except images
    // (SVG is an exception), gRPC, SSE and bodies under 32 bytes, and it skips
    // responses that already carry a `content-encoding`, so precompressed assets
    // are not encoded twice.
    // Cookie parsing must happen before any handler or middleware that reads cookies.
    .layer(auth::cookie_layer())
    .layer(CompressionLayer::new())
    .layer(middleware::from_fn(cache_policy))
    .layer(TraceLayer::new_for_http());

    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("listening on http://{addr}");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

async fn health(State(state): State<Arc<AppState>>) -> Json<Health> {
    Json(Health {
        name: "web-desktop".to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        uptime_secs: state.started.elapsed().as_secs(),
    })
}

async fn catalog_handler(State(state): State<Arc<AppState>>) -> Json<Catalog> {
    let mut catalog = state.catalog.clone();
    if let Some(dir) = &state.apps_dir {
        // Rescanned per request: a few small file reads, and it means `cargo xtask
        // build-app` is picked up by the next page load rather than a server restart.
        catalog.apps.extend(apps::scan(dir));
    }
    Json(catalog)
}

/// Set up the sandboxed root: `WEB_DESKTOP_ROOT`, else `~/web-desktop`.
///
/// Whether it is writable depends on where it came from. A directory the server
/// created for this purpose is fair game; one the operator pointed at is not, until
/// they opt in — and either way the frontend is told which, so it can explain rather
/// than fail on save.
fn init_fs() -> Result<Option<FsRoot>, String> {
    let disabled = std::env::var("WEB_DESKTOP_FS")
        .map(|v| {
            matches!(
                v.to_ascii_lowercase().as_str(),
                "off" | "0" | "false" | "disabled"
            )
        })
        .unwrap_or(false);
    if disabled {
        return Ok(None);
    }

    let (path, chosen_root) = match std::env::var_os("WEB_DESKTOP_ROOT") {
        Some(dir) => (PathBuf::from(dir), true),
        None => (home_dir().join("web-desktop"), false),
    };

    let requested = std::env::var("WEB_DESKTOP_FS_WRITE").ok().map(|v| {
        matches!(
            v.to_ascii_lowercase().as_str(),
            "on" | "1" | "true" | "yes" | "enabled"
        )
    });
    let writable = requested.unwrap_or(!chosen_root);
    let readonly_reason = (!writable).then(|| match requested {
        Some(_) => "editing is switched off on this server (WEB_DESKTOP_FS_WRITE=off); start it with WEB_DESKTOP_FS_WRITE=on to allow changes".to_owned(),
        None => "this root was chosen with WEB_DESKTOP_ROOT, so it is read-only until you start the server with WEB_DESKTOP_FS_WRITE=on".to_owned(),
    });

    let protected = protected_paths();
    if !protected.is_empty() {
        tracing::info!("read-only inside the root: {}", protected.join(", "));
    }

    let (root, created) = FsRoot::new(&path, writable, readonly_reason, protected)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if created {
        tracing::info!("created sandbox at {}", root.root().display());
        if let Err(err) = seed(root.root()) {
            tracing::warn!("could not write sample files: {err}");
        }
    }
    Ok(Some(root))
}

/// Paths from `WEB_DESKTOP_FS_READONLY`, cleaned into the same root-relative shape the
/// rest of the fence uses.
///
/// A rule that cannot be understood is dropped with a warning rather than kept in some
/// half-working form: a protection that silently protects the wrong thing, or nothing,
/// is worse than no protection and a line in the log.
fn protected_paths() -> Vec<String> {
    let raw = std::env::var("WEB_DESKTOP_FS_READONLY").unwrap_or_default();
    let mut kept: Vec<String> = Vec::new();
    for piece in raw.split(',') {
        let piece = piece.trim().trim_matches('/');
        if piece.is_empty() {
            continue;
        }
        let mut parts = Vec::new();
        let mut ok = true;
        for part in piece.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    tracing::warn!(
                        "ignoring WEB_DESKTOP_FS_READONLY rule `{piece}`: it contains `..`"
                    );
                    ok = false;
                    break;
                }
                other => parts.push(other),
            }
        }
        if ok && !parts.is_empty() {
            kept.push(parts.join("/"));
        }
    }
    kept.sort();
    kept.dedup();
    kept
}

/// Fill a brand new sandbox with a few files, so the first run shows something
/// instead of an empty folder. Only ever called when we created the directory.
fn seed(root: &std::path::Path) -> std::io::Result<()> {
    let notes = root.join("notes");
    std::fs::create_dir_all(&notes)?;
    std::fs::write(
        root.join("README.txt"),
        "This folder is the sandbox for the web desktop's Files app.\n\n\
         The backend serves it over /api/fs/*, fenced to this directory: nothing\n\
         outside it is reachable, and links that point out are refused. Because\n\
         this sandbox was created for the purpose, it is read-write; a root you\n\
         point at yourself with WEB_DESKTOP_ROOT stays read-only until you start\n\
         the server with WEB_DESKTOP_FS_WRITE=on.\n\n\
         Delete these sample files whenever you like.\n",
    )?;
    std::fs::write(
        notes.join("todo.md"),
        "# todo\n\n- [x] window manager\n- [x] real file browser\n- [ ] write support\n",
    )?;
    std::fs::write(
        notes.join("scratch.rs"),
        "fn main() {\n    println!(\"hello from the sandbox\");\n}\n",
    )?;
    std::fs::write(
        root.join(".hidden-example"),
        "dotfiles are hidden by default\n",
    )?;
    Ok(())
}

fn home_dir() -> PathBuf {
    // `std::env::home_dir` is deprecated; HOME covers the platforms this targets.
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Cache policy, in one place so the three cases cannot drift apart.
///
/// * Content-hashed assets (trunk's `filehash`), where the URL changes whenever
///   the bytes do: cached forever.
/// * Everything under `/api/fs/`: `no-store`. A file browser must never show a
///   stale view of a file the user just edited, and none of these responses carry
///   validators, so `no-cache` would mean a full refetch anyway.
/// * The rest, `index.html` above all, since it is what points at the hashes:
///   revalidate.
///
/// A handler that sets its own policy still wins.
async fn cache_policy(req: Request, next: Next) -> Response {
    let path = req.uri().path();
    let value = if looks_hashed(path) {
        "public, max-age=31536000, immutable"
    } else if path.starts_with("/api/fs/") {
        "no-store"
    } else {
        "no-cache"
    };

    let mut response = next.run(req).await;
    if !response.headers().contains_key(header::CACHE_CONTROL) {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static(value));
    }
    response
}

/// Whether a path carries a trunk-style content hash, e.g.
/// `client-7d4238f865daf939_bg.wasm` or `style-b42eb280e7a76748.css`.
fn looks_hashed(path: &str) -> bool {
    let Some(file) = path.rsplit('/').next() else {
        return false;
    };
    // The hash width varies (15 and 16 hex characters both turn up, because the wasm
    // is named `client-<hash>_bg.wasm`), so look for a plausible hex run rather than
    // an exact width. Trunk owns the names in its output directory, and a false
    // positive there would only mean an unnecessarily long cache lifetime.
    file.split('-')
        .skip(1)
        .any(|segment| segment.chars().take_while(char::is_ascii_hexdigit).count() >= 12)
}

/// Find the trunk output dir, accepting a few working directories so that
/// `cargo run -p server` works from the workspace root or from `crates/server`.
fn resolve_dist() -> PathBuf {
    let mut candidates = Vec::new();
    if let Ok(explicit) = std::env::var("WEB_DESKTOP_DIST") {
        candidates.push(PathBuf::from(explicit));
    }
    candidates.push(PathBuf::from("crates/client/dist"));
    candidates.push(PathBuf::from("../client/dist"));
    candidates.push(PathBuf::from("dist"));
    candidates
        .iter()
        .find(|p| p.is_dir())
        .cloned()
        .unwrap_or_else(|| PathBuf::from("crates/client/dist"))
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("shutting down");
}
