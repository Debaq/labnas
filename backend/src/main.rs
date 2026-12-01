mod config;
mod db;
mod events;
mod handlers;
mod middleware;
mod models;
mod state;
mod secrets;
mod storage;
mod tls;
mod totp;
mod updater;
mod netguard;
mod bridge;
mod ai;
mod textutil;
mod module_tasks;
mod ledger;
mod proc;
mod error;
mod roles;
mod modules;
mod finance;

use axum::{
    http::Method,
    middleware as axum_mw,
    routing::{any, delete, get, post, put},
    Router,
};
use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Instant};
use tokio::sync::Mutex;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::services::{ServeDir, ServeFile};

use state::AppState;

#[tokio::main]
async fn main() {
    // Usado por el updater para verificar un binario recien descargado
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("{}", updater::CURRENT_VERSION);
        return;
    }

    updater::init();

    // Proveedor criptografico de rustls: ring (compila en musl/ARM sin aws-lc)
    let _ = rustls::crypto::ring::default_provider().install_default();

    // Version recien instalada que no logra arrancar => restaurar la anterior
    if updater::startup_check() {
        restart_self();
    }

    warn_if_root();

    let pool = db::init_db();

    // Ajustes de arranque
    let (mdns_enabled, mdns_hostname, upload_limit_mb) = {
        let conn = pool.get().expect("DB pool error at startup");
        let mdns_enabled = db::get_setting_bool(&conn, "mdns_enabled");
        let mdns_hostname = db::get_setting(&conn, "mdns_hostname")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "labnas".to_string());
        let upload_limit_mb = db::get_setting_u32(&conn, "upload_limit_mb", 50);
        (mdns_enabled, mdns_hostname, upload_limit_mb)
    };

    let state = new_state(pool);
    let shutdown = state.shutdown.clone();
    let restart_requested = state.restart_requested.clone();
    println!("[LabNAS] Sesiones restauradas: {}", state.sessions.lock().await.len());

    // Start mDNS if enabled
    if mdns_enabled {
        let hostname = mdns_hostname.clone();
        match handlers::system::start_mdns_service(&hostname) {
            Ok(svc) => {
                println!("[mDNS] Activo: http://{}.local:3001", hostname);
                *state.mdns_service.lock().await = Some(svc);
            }
            Err(e) => eprintln!("[mDNS] Error: {}", e),
        }
    }

    let api = build_api(&state, upload_limit_mb);

    // Background tasks: siempre activas (infraestructura)
    tokio::spawn(handlers::notifications::telegram_bot_loop(state.clone()));
    tokio::spawn(handlers::notifications::task_reminder_loop(state.clone()));
    tokio::spawn(handlers::notifications::daily_notification_loop(state.clone()));
    tokio::spawn(handlers::system::update_check_loop(state.clone()));
    tokio::spawn(handlers::audit::audit_cleanup_loop(state.clone()));
    tokio::spawn(handlers::ledger::ledger_watch_loop(state.clone()));
    tokio::spawn(handlers::backups::backup_scheduler_loop(state.clone()));
    tokio::spawn(handlers::trash::trash_cleanup_loop(state.clone()));
    tokio::spawn(handlers::smart::smart_monitor_loop(state.clone()));
    tokio::spawn(handlers::snapshots::snapshot_loop(state.clone()));

    // Background tasks por modulo: se inician y detienen al encender o apagar el modulo
    module_tasks::start_enabled(&state).await;

    // Static files
    let static_dir = static_dir();

    let addr = SocketAddr::from(([0, 0, 0, 0], 3001));

    let app = if let Some(static_path) = static_dir {
        let static_path = std::fs::canonicalize(&static_path).unwrap_or(static_path);
        println!("Sirviendo frontend desde: {}", static_path.display());
        let index = static_path.join("index.html");
        let serve_dir = ServeDir::new(&static_path).not_found_service(ServeFile::new(&index));
        api.fallback_service(serve_dir)
    } else {
        println!("No se encontro directorio de frontend estatico.");
        println!("  Usa LABNAS_STATIC=/ruta/a/dist o ejecuta en modo desarrollo.");
        api
    };

    // Puente PHP: los pedidos de internet se ejecutan contra este mismo router
    tokio::spawn(bridge::bridge_loop(state.clone(), app.clone()));

    let local_ip = local_ip_address::local_ip()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|_| "0.0.0.0".to_string());

    // Check firewall
    check_firewall().await;

    // Check Tailscale
    let tailscale_ip = check_tailscale().await;

    println!("LabNAS corriendo en:");
    println!("  Local:  http://localhost:3001");
    println!("  Red:    http://{}:3001", local_ip);

    // HTTPS con el mismo router (3443, y 443 si hay permiso)
    let (https_port, tls_redirect) = start_https(&state, app.clone(), shutdown.clone()).await;
    if let Some(p) = https_port {
        let port = if p == 443 { String::new() } else { format!(":{}", p) };
        println!("  \x1b[32mHTTPS:  https://{}{}\x1b[0m", local_ip, port);
    }

    // HTTP: opcionalmente redirige a HTTPS (salvo sensores, health y localhost)
    let app = match https_port {
        Some(p) if tls_redirect => {
            println!("  HTTP redirige a HTTPS");
            app.layer(axum_mw::from_fn(tls::redirect_middleware))
                .layer(axum::Extension(tls::Redirect { https_port: p }))
        }
        _ => app,
    };

    // Puerto 80 (requiere CAP_NET_BIND_SERVICE, ver servicio systemd)
    let has_port_80 = match tokio::net::TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], 80))).await {
        Ok(listener_80) => {
            let app_80 = app.clone();
            let shutdown_80 = shutdown.clone();
            tokio::spawn(async move {
                axum::serve(listener_80, app_80)
                    .with_graceful_shutdown(async move { shutdown_80.cancelled().await; })
                    .await
                    .ok();
            });
            println!("  \x1b[32mWeb:    http://{}\x1b[0m (puerto 80)", local_ip);
            true
        }
        Err(_) => {
            println!("  \x1b[33m(Puerto 80 no disponible: requiere CAP_NET_BIND_SERVICE, ver servicio systemd)\x1b[0m");
            false
        }
    };

    if mdns_enabled {
        if has_port_80 {
            println!("  \x1b[32mLocal:  http://{}.local\x1b[0m", mdns_hostname);
        } else {
            println!("  Local:  http://{}.local:3001", mdns_hostname);
        }
    }
    if let Some(ref ts_ip) = tailscale_ip {
        println!("  \x1b[32mRemoto: http://{}:3001 (Tailscale)\x1b[0m", ts_ip);
    }

    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();

    // Si esta version viene de una actualizacion, confirmarla tras mantenerse viva
    tokio::spawn(async {
        tokio::time::sleep(updater::CONFIRM_AFTER).await;
        updater::confirm_update();
    });
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown.cancelled().await;
            println!("LabNAS apagandose...");
        })
        .await
        .unwrap();

    if restart_requested.load(std::sync::atomic::Ordering::SeqCst) {
        restart_self();
    }
}

/// Levanta HTTPS si esta activo. Devuelve (puerto principal, redirigir HTTP).
async fn start_https(
    state: &AppState,
    app: Router,
    shutdown: tokio_util::sync::CancellationToken,
) -> (Option<u16>, bool) {
    let Ok(settings) = db::db_op(&state.db, |c| Ok(tls::load_settings(c))).await else { return (None, false) };
    if !settings.enabled {
        return (None, false);
    }
    let paths = db::db_op(&state.db, |c| tls::active_paths(c).map(|(cert, key, _)| (cert, key))).await;
    let (cert, key) = match paths {
        Ok(p) => p,
        Err((_, e)) => {
            eprintln!("[TLS] Sin certificado, HTTPS desactivado: {}", e);
            return (None, false);
        }
    };
    let config = match tls::rustls_config(&cert, &key).await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[TLS] {}", e);
            return (None, false);
        }
    };
    tls::set_live(config.clone());

    let mut main_port = None;
    for port in [443u16, tls::HTTPS_PORT] {
        let Ok(listener) = std::net::TcpListener::bind(("0.0.0.0", port)) else {
            if port == tls::HTTPS_PORT {
                eprintln!("[TLS] No se pudo abrir el puerto {}", port);
            }
            continue;
        };
        let _ = listener.set_nonblocking(true);
        let server = match axum_server::tls_rustls::from_tcp_rustls(listener, config.clone()) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[TLS] Puerto {}: {}", port, e);
                continue;
            }
        };
        let handle = axum_server::Handle::new();
        let (h, sd) = (handle.clone(), shutdown.clone());
        tokio::spawn(async move {
            sd.cancelled().await;
            h.graceful_shutdown(Some(std::time::Duration::from_secs(5)));
        });
        let app = app.clone();
        tokio::spawn(async move {
            let _ = server.handle(handle).serve(app.into_make_service()).await;
        });
        main_port.get_or_insert(port);
    }
    (main_port, settings.redirect)
}

/// Re-ejecuta el binario (tras una actualizacion). Los sockets se cierran solos (CLOEXEC).
fn restart_self() {
    use std::os::unix::process::CommandExt;
    let Ok(exe) = updater::exe_path() else {
        eprintln!("[LabNAS] No se pudo determinar el ejecutable para reiniciar");
        std::process::exit(1);
    };
    println!("[LabNAS] Reiniciando {}...", exe.display());
    let err = std::process::Command::new(&exe)
        .args(std::env::args_os().skip(1))
        .exec();
    eprintln!("[LabNAS] Error al reiniciar: {}", err);

    // El binario nuevo no se pudo ejecutar: volver al anterior e intentar de nuevo
    if updater::swap_rollback().is_ok() {
        let err = std::process::Command::new(&exe)
            .args(std::env::args_os().skip(1))
            .exec();
        eprintln!("[LabNAS] Error al reiniciar la version anterior: {}", err);
    }
    std::process::exit(1);
}

fn warn_if_root() {
    // SAFETY: geteuid no tiene precondiciones
    if unsafe { libc::geteuid() } == 0 {
        println!("\x1b[33m⚠ LabNAS esta corriendo como root.\x1b[0m");
        println!("  Se recomienda correrlo como un usuario normal (ver README: servicio systemd).");
        println!("  Como root, cualquier fallo en la app expone el sistema completo.\n");
    }
}

async fn check_tailscale() -> Option<String> {
    let output = tokio::process::Command::new("tailscale")
        .args(["ip", "-4"])
        .output()
        .await
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let ip = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if ip.is_empty() {
        println!("\n  \x1b[33mTailscale instalado pero no conectado.\x1b[0m");
        println!("  \x1b[36mEjecuta: sudo tailscale up\x1b[0m\n");
        return None;
    }

    println!("\n  \x1b[32m✓ Tailscale activo: {}\x1b[0m", ip);
    Some(ip)
}

async fn check_firewall() {
    // Check if ufw is active
    let Ok(output) = tokio::process::Command::new("ufw")
        .arg("status")
        .output()
        .await
    else {
        return; // ufw not installed, no problem
    };

    let text = String::from_utf8_lossy(&output.stdout).to_string();
    if !text.contains("Status: active") {
        return; // ufw inactive
    }

    let needs_3001 = !text.contains("3001");
    let needs_80 = !text.contains("80/tcp") && !text.contains(" 80 ");

    if !needs_3001 && !needs_80 {
        return;
    }

    println!("\n  \x1b[33m⚠ FIREWALL: ufw esta activo, abriendo puertos necesarios...\x1b[0m");

    // Try to open automatically if running as root
    if std::env::var("USER").unwrap_or_default() == "root"
        || std::env::var("SUDO_USER").is_ok()
    {
        if needs_3001 {
            let result = tokio::process::Command::new("ufw")
                .args(["allow", "3001"])
                .output()
                .await;
            match result {
                Ok(out) if out.status.success() => println!("  \x1b[32m✓ Puerto 3001 abierto\x1b[0m"),
                _ => println!("  \x1b[31m✗ No se pudo abrir 3001\x1b[0m"),
            }
        }
        if needs_80 {
            let result = tokio::process::Command::new("ufw")
                .args(["allow", "80"])
                .output()
                .await;
            match result {
                Ok(out) if out.status.success() => println!("  \x1b[32m✓ Puerto 80 abierto\x1b[0m"),
                _ => println!("  \x1b[31m✗ No se pudo abrir 80\x1b[0m"),
            }
        }
        println!();
        return;
    }

    println!("  \x1b[36m  Ejecuta: sudo ufw allow 3001 && sudo ufw allow 80\x1b[0m\n");
}

/// Estado de la app a partir de la DB (modulos activos y sesiones vigentes)
fn new_state(pool: db::DbPool) -> AppState {
    let (enabled_modules, sessions) = {
        let conn = pool.get().expect("DB pool error at startup");
        let enabled: std::collections::HashSet<String> =
            db::get_enabled_module_ids(&conn).into_iter().collect();
        (enabled, handlers::auth::load_sessions(&conn))
    };

    AppState {
        scanned_hosts: Arc::new(Mutex::new(Vec::new())),
        start_time: Instant::now(),
        db: pool,
        http_client: reqwest::Client::new(),
        shutdown: tokio_util::sync::CancellationToken::new(),
        sessions: Arc::new(Mutex::new(sessions)),
        link_codes: Arc::new(Mutex::new(std::collections::HashMap::new())),
        share_links: Arc::new(Mutex::new(std::collections::HashMap::new())),
        tg_terminals: Arc::new(Mutex::new(std::collections::HashMap::new())),
        mdns_service: Arc::new(Mutex::new(None)),
        music: Arc::new(Mutex::new(handlers::music::MusicState::default())),
        music_process: Arc::new(Mutex::new(None)),
        update_cache: Arc::new(Mutex::new(state::UpdateCache::default())),
        sensors: Arc::new(Mutex::new(state::SensorState::default())),
        enabled_modules: Arc::new(Mutex::new(enabled_modules)),
        login_failures: Arc::new(Mutex::new(std::collections::HashMap::new())),
        restart_requested: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        events: events::EventBus::default(),
        module_tasks: module_tasks::ModuleTasks::default(),
    }
}

/// Origenes externos autorizados por CORS (`LABNAS_CORS_ORIGINS`, separados por coma).
/// Por defecto ninguno: la web, el visor y el proxy de desarrollo son mismo origen.
fn cors_origins() -> Vec<axum::http::HeaderValue> {
    std::env::var("LABNAS_CORS_ORIGINS")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|o| !o.is_empty())
        .filter_map(|o| o.parse().ok())
        .collect()
}

/// API completa: rutas + limite de subida + permisos (+ CORS solo si se configuro)
/// Carpeta del frontend compilado (LABNAS_STATIC, junto al binario o en el repo)
pub fn static_dir() -> Option<PathBuf> {
    let exe_dir = updater::install_dir().unwrap_or_else(|_| PathBuf::from("."));
    std::env::var("LABNAS_STATIC").map(PathBuf::from).ok().or_else(|| {
        let candidates = [
            exe_dir.join("dist"),
            exe_dir.join("../frontend/dist"),
            PathBuf::from("../frontend/dist"),
            PathBuf::from("frontend/dist"),
        ];
        candidates.into_iter().find(|p| p.join("index.html").exists())
    })
}

fn build_api(state: &AppState, upload_limit_mb: u32) -> Router {
    let api = api_routes()
        .layer(axum::extract::DefaultBodyLimit::max(upload_limit_mb as usize * 1024 * 1024))
        .layer(axum_mw::from_fn_with_state(state.clone(), middleware::permission_check));

    let origins = cors_origins();
    let api = if origins.is_empty() {
        api
    } else {
        println!("[LabNAS] CORS habilitado para: {:?}", origins);
        api.layer(
            CorsLayer::new()
                .allow_origin(AllowOrigin::list(origins))
                .allow_methods([Method::GET, Method::POST, Method::PUT, Method::DELETE, Method::OPTIONS])
                .allow_headers([axum::http::header::AUTHORIZATION, axum::http::header::CONTENT_TYPE]),
        )
    };
    api.with_state(state.clone())
}

/// Todas las rutas de la API (sin estado ni capas). `Router::route` hace panic ante
/// rutas duplicadas; el test `rutas_sin_conflictos` lo detecta en CI.
fn api_routes() -> Router<AppState> {
    Router::new()
        // Auth
        .route("/api/auth/has-users", get(handlers::auth::has_users))
        .route("/api/auth/register", post(handlers::auth::register))
        .route("/api/auth/login", post(handlers::auth::login))
        .route("/api/auth/me", get(handlers::auth::me))
        .route("/api/auth/logout", post(handlers::auth::logout))
        .route("/api/auth/password", post(handlers::auth::change_password))
        .route("/api/auth/rename", post(handlers::auth::rename_user))
        .route("/api/auth/users", get(handlers::auth::list_users))
        .route("/api/auth/usernames", get(handlers::auth::list_usernames))
        .route("/api/auth/users/{username}/role", post(handlers::auth::set_user_role))
        .route("/api/auth/users/{username}", delete(handlers::auth::delete_user))
        // Roles y permisos por modulo (admin)
        .route("/api/roles", get(handlers::roles::list).post(handlers::roles::create))
        .route("/api/roles/{id}", put(handlers::roles::update).delete(handlers::roles::remove))
        .route("/api/roles/{id}/reset", post(handlers::roles::reset))
        .route("/api/auth/link-code", post(handlers::auth::generate_link_code))
        .route("/api/auth/2fa", get(handlers::twofa::status))
        .route("/api/auth/2fa/setup", post(handlers::twofa::setup))
        .route("/api/auth/2fa/enable", post(handlers::twofa::enable))
        .route("/api/auth/2fa/disable", post(handlers::twofa::disable))
        .route("/api/auth/2fa/recovery", post(handlers::twofa::regenerate_recovery))
        .route("/api/auth/2fa/app-password", post(handlers::twofa::app_password))
        .route("/api/auth/users/{username}/2fa", delete(handlers::twofa::admin_reset))
        .route("/api/notifications/telegram/chat/{chat_id}/link", post(handlers::auth::admin_link_chat))
        // Eventos en tiempo real
        .route("/api/live/ticket", post(events::create_ticket))
        .route("/api/live", get(events::events_ws))
        // Respaldos (admin)
        .route("/api/backups", get(handlers::backups::list_backups))
        .route("/api/backups", post(handlers::backups::create_backup))
        .route("/api/backups/{id}", put(handlers::backups::update_backup))
        .route("/api/backups/{id}", delete(handlers::backups::delete_backup))
        .route("/api/backups/{id}/run", post(handlers::backups::run_backup_now))
        .route("/api/backups/{id}/snapshots", get(handlers::backups::list_snapshots))
        .route("/api/backups/{id}/restore", post(handlers::backups::restore_snapshot))
        .route("/api/backups/{id}/check", post(handlers::backups::check_repository))
        // Auditoria (admin)
        .route("/api/audit", get(handlers::audit::list_audit))
        // Bitacora inalterable (admin)
        .route("/api/ledger", get(handlers::ledger::list))
        .route("/api/ledger/verify", get(handlers::ledger::verify))
        .route("/api/ledger/export", get(handlers::ledger::export))
        .route("/api/ledger/anchor", post(handlers::ledger::anchor))
        .route("/api/ledger/notes", post(handlers::ledger::add_note))
        .route("/api/ledger/{seq}/annul", post(handlers::ledger::annul))
        .route("/api/ledger/{seq}/files", get(handlers::ledger::check_files))
        // Health
        .route("/api/health", get(handlers::system::health_handler))
        // Modules
        .route("/api/modules", get(handlers::modules::list_modules))
        .route("/api/modules/{id}", put(handlers::modules::toggle_module))
        .route("/api/modules/order", put(handlers::modules::reorder_modules))
        // Files
        .route("/api/files", get(handlers::files::list_files))
        .route("/api/files", delete(handlers::files::delete_file))
        .route("/api/files/upload", post(handlers::files::upload_file))
        .route("/api/files/download", get(handlers::files::download_file))
        .route("/api/files/directory", post(handlers::files::create_directory))
        .route("/api/files/quickaccess", get(handlers::files::quick_access))
        .route("/api/files/preview-token", post(handlers::files::create_preview_token))
        .route("/api/preview/{token}/{name}", get(handlers::files::serve_preview))
        .route("/api/files/webdav", get(handlers::webdav::get_settings))
        .route("/api/files/webdav", put(handlers::webdav::set_settings))
        // WebDAV (autenticacion Basic propia; fuera de /api)
        .route("/dav", any(handlers::webdav::handle))
        .route("/dav/", any(handlers::webdav::handle))
        .route("/dav/{*path}", any(handlers::webdav::handle))
        .route("/api/files/roots", get(handlers::files::get_roots))
        .route("/api/files/roots", put(handlers::files::set_roots))
        // Papelera
        .route("/api/trash", get(handlers::trash::list_trash))
        .route("/api/trash", delete(handlers::trash::empty_trash))
        .route("/api/trash/{id}", delete(handlers::trash::delete_item))
        .route("/api/trash/{id}/restore", post(handlers::trash::restore_item))
        // Storage & System
        .route("/api/storage", get(handlers::system::storage_info))
        .route("/api/system/disks", get(handlers::system::system_disks))
        .route("/api/system/info", get(handlers::system::system_info_handler))
        .route("/api/system/shutdown", post(handlers::system::shutdown_handler))
        .route("/api/system/autostart", get(handlers::system::autostart_status))
        .route("/api/system/update/check", get(handlers::system::check_update))
        .route("/api/system/update/force-check", post(handlers::system::force_check_update))
        .route("/api/system/upload-limit", post(handlers::system::set_upload_limit))
        .route("/api/system/update/do", post(handlers::system::do_update))
        .route("/api/system/reinstall", post(handlers::system::reinstall))
        .route("/api/system/tls", get(tls::get_tls))
        .route("/api/system/tls", put(tls::set_tls))
        .route("/api/system/tls/regenerate", post(tls::regenerate))
        .route("/api/tls/cert.pem", get(tls::download_cert))
        .route("/api/setup", get(handlers::setup::get_setup))
        .route("/api/setup/done", post(handlers::setup::finish_setup))
        .route("/api/snapshots", get(handlers::snapshots::get_snapshots))
        .route("/api/snapshots/config", put(handlers::snapshots::set_config))
        .route("/api/snapshots/now", post(handlers::snapshots::snapshot_now))
        .route("/api/system/smart", get(handlers::smart::get_smart))
        .route("/api/system/smart", put(handlers::smart::set_smart))
        .route("/api/system/rollback", get(handlers::system::rollback_status))
        .route("/api/system/rollback", post(handlers::system::do_rollback))
        .route("/api/system/branding", get(handlers::system::get_branding))
        .route("/api/system/branding", post(handlers::system::set_branding))
        .route("/api/system/mdns", get(handlers::system::get_mdns_status))
        .route("/api/system/mdns", post(handlers::system::set_mdns))
        .route("/api/system/services", get(handlers::system::get_services))
        .route("/api/system/services", post(handlers::system::add_service))
        .route("/api/system/services/{port}", delete(handlers::system::delete_service))
        .route("/api/system/services/{port}", put(handlers::system::update_service))
        // Network
        .route("/api/network/scan", post(handlers::network::scan_network))
        .route("/api/network/hosts", get(handlers::network::get_hosts))
        .route("/api/network/device/{mac}", post(handlers::network::label_host))
        .route("/api/network/wake/{mac}", post(handlers::network::wake_host))
        .route("/api/network/device/{mac}", delete(handlers::network::unlabel_host))
        // Music
        .route("/api/music/search", get(handlers::music::search))
        .route("/api/music/play", post(handlers::music::play))
        .route("/api/music/next", post(handlers::music::next))
        .route("/api/music/current", get(handlers::music::current))
        .route("/api/music/stop", post(handlers::music::stop))
        .route("/api/music/pause", post(handlers::music::pause))
        .route("/api/music/previous", post(handlers::music::previous))
        .route("/api/music/queue", delete(handlers::music::queue_remove))
        .route("/api/music/history", get(handlers::music::history))
        .route("/api/music/recommend", post(handlers::music::recommend))
        .route("/api/music/radio", post(handlers::music::radio))
        .route("/api/music/lucky", post(handlers::music::lucky))
        .route("/api/music/lastfm-key", post(handlers::music::set_lastfm_key))
        .route("/api/music/volume", post(handlers::music::set_volume))
        .route("/api/music/seek", post(handlers::music::seek))
        .route("/api/music/queue/play/{index}", post(handlers::music::queue_play))
        .route("/api/music/queue/move", post(handlers::music::queue_move))
        .route("/api/music/queue/clear", post(handlers::music::queue_clear))
        .route("/api/music/shuffle", post(handlers::music::toggle_shuffle))
        .route("/api/music/repeat", post(handlers::music::toggle_repeat))
        .route("/api/music/mpv-args", get(handlers::music::get_mpv_args))
        .route("/api/music/mpv-args", post(handlers::music::set_mpv_args))
        .route("/api/music/video", post(handlers::music::set_video))
        .route("/api/music/screens", get(handlers::music::list_screens))
        .route("/api/music/tray/{platform}", get(handlers::music::download_tray))
        .route("/api/music/playlists", get(handlers::music::list_playlists))
        .route("/api/music/playlists", post(handlers::music::create_playlist))
        .route("/api/music/playlists/save-queue", post(handlers::music::save_queue_as_playlist))
        .route("/api/music/playlists/{id}", put(handlers::music::update_playlist))
        .route("/api/music/playlists/{id}", delete(handlers::music::delete_playlist))
        .route("/api/music/playlists/{id}/tracks", post(handlers::music::add_track_to_playlist))
        .route("/api/music/playlists/{id}/tracks/{index}", delete(handlers::music::remove_track_from_playlist))
        .route("/api/music/playlists/{id}/tracks/move", post(handlers::music::move_track_in_playlist))
        .route("/api/music/playlists/{id}/load", post(handlers::music::load_playlist))
        .route("/api/music/radios/search", get(handlers::music::search_stations))
        .route("/api/music/radios/countries", get(handlers::music::list_countries))
        .route("/api/music/radios/saved", get(handlers::music::saved_stations))
        .route("/api/music/radios/play", post(handlers::music::play_station))
        .route("/api/music/radios/favorites", post(handlers::music::add_favorite))
        .route("/api/music/radios/favorites/{uuid}", delete(handlers::music::remove_favorite))
        .route("/api/music/radios/custom", post(handlers::music::add_custom))
        // Terminal
        .route("/api/terminal", get(handlers::terminal::terminal_handler))
        // Printers 3D
        .route("/api/printers3d", get(handlers::printers3d::list_printers))
        .route("/api/printers3d", post(handlers::printers3d::add_printer))
        .route("/api/printers3d/detect", post(handlers::printers3d::detect_printers))
        .route("/api/printers3d/test-home", post(handlers::printers3d::test_home))
        .route("/api/printers3d/timelapse", get(handlers::printers3d::get_timelapse))
        .route("/api/printers3d/timelapse", put(handlers::printers3d::set_timelapse))
        .route("/api/printers3d/queue", get(handlers::printers3d::list_queue))
        .route("/api/printers3d/queue", post(handlers::printers3d::add_to_queue))
        .route("/api/printers3d/queue/reorder", post(handlers::printers3d::reorder_queue))
        .route("/api/printers3d/queue/{id}", put(handlers::printers3d::update_queue_item))
        .route("/api/printers3d/queue/{id}", delete(handlers::printers3d::delete_queue_item))
        .route("/api/printers3d/sections", get(handlers::printers3d::list_sections))
        .route("/api/printers3d/sections", post(handlers::printers3d::add_section))
        .route("/api/printers3d/sections/reorder", put(handlers::printers3d::reorder_sections))
        .route("/api/printers3d/sections/{id}", put(handlers::printers3d::update_section))
        .route("/api/printers3d/sections/{id}", delete(handlers::printers3d::delete_section))
        .route("/api/printers3d/{id}", delete(handlers::printers3d::delete_printer))
        .route("/api/printers3d/{id}", put(handlers::printers3d::update_printer))
        .route("/api/printers3d/{id}/status", get(handlers::printers3d::printer_status))
        .route("/api/printers3d/{id}/upload", post(handlers::printers3d::upload_gcode))
        .route("/api/printers3d/{id}/control", post(handlers::printers3d::control_print))
        .route("/api/printers3d/{id}/preheat", post(handlers::printers3d::preheat))
        .route("/api/printers3d/{id}/home", post(handlers::printers3d::home_axes))
        .route("/api/printers3d/{id}/jog", post(handlers::printers3d::jog))
        .route("/api/printers3d/{id}/gcode", post(handlers::printers3d::send_gcode))
        .route("/api/printers3d/{id}/files", get(handlers::printers3d::list_printer_files))
        .route("/api/printers3d/{id}/files/{filename}/print", post(handlers::printers3d::print_file))
        .route("/api/printers3d/{id}/files/{filename}", delete(handlers::printers3d::delete_printer_file))
        .route("/api/printers3d/{id}/camera", get(handlers::printers3d::camera_snapshot))
        .route("/api/printers3d/{id}/reorder", put(handlers::printers3d::reorder_printer))
        // CUPS Printing
        .route("/api/printing/printers", get(handlers::printing::list_printers))
        .route("/api/printing/printers/{name}/options", get(handlers::printing::printer_options))
        .route("/api/printing/printers/{name}/enable", post(handlers::printing::enable_printer))
        .route("/api/printing/printers/{name}/disable", post(handlers::printing::disable_printer))
        .route("/api/printing/printers/{name}/visibility", post(handlers::printing::set_printer_visibility))
        .route("/api/printing/printers/{name}/wake", post(handlers::printing::wake_printer_endpoint))
        .route("/api/printing/print", post(handlers::printing::print_upload))
        .route("/api/printing/print-file", post(handlers::printing::print_file_path))
        .route("/api/printing/jobs", get(handlers::printing::list_jobs))
        .route("/api/printing/jobs/{id}", delete(handlers::printing::cancel_job))
        .route("/api/printing/printers/{name}/stats", get(handlers::printing::get_printer_stats))
        .route("/api/printing/printers/{name}/costs", post(handlers::printing::set_printer_costs))
        .route("/api/printing/printers/{name}/stats/reset", post(handlers::printing::reset_printer_stats))
        .route("/api/printing/user-costs", get(handlers::printing::get_all_user_costs))
        .route("/api/printing/my-costs", get(handlers::printing::get_my_costs))
        .route("/api/printing/ipp", get(handlers::printing::get_ipp_info))
        .route("/api/printing/ipp/token", post(handlers::printing::regenerate_ipp_token).delete(handlers::printing::revoke_ipp_token))
        .route("/api/cameras", get(handlers::cameras::list_cameras).post(handlers::cameras::create_camera))
        .route("/api/cameras/settings", put(handlers::cameras::update_settings))
        .route("/api/cameras/detect", get(handlers::cameras::detect_devices))
        .route("/api/cameras/recording-now", get(handlers::cameras::recording_now_list))
        .route("/api/cameras/detectors", get(handlers::cameras::detect::list_detectors).post(handlers::cameras::detect::create_detector))
        .route("/api/cameras/detectors/test", post(handlers::cameras::detect::test_detector))
        .route("/api/cameras/detectors/watchers", put(handlers::cameras::detect::set_watchers))
        .route("/api/cameras/detectors/{id}", put(handlers::cameras::detect::update_detector).delete(handlers::cameras::detect::delete_detector))
        .route("/api/cameras/detections", get(handlers::cameras::detect::list_detections))
        .route("/api/cameras/ai/model", post(handlers::cameras::detect::prepare_model))
        .route("/api/cameras/obico", get(handlers::cameras::obico::get_obico).put(handlers::cameras::obico::set_obico))
        .route("/api/cameras/frame/{token}", get(handlers::cameras::obico::serve_frame))
        .route("/api/cameras/recordings", get(handlers::cameras::list_recordings))
        .route("/api/cameras/recordings/{id}", delete(handlers::cameras::delete_recording))
        .route("/api/cameras/recordings/{id}/download", get(handlers::cameras::download_recording))
        .route("/api/cameras/{id}", put(handlers::cameras::update_camera).delete(handlers::cameras::delete_camera))
        .route("/api/cameras/{id}/stream", get(handlers::cameras::stream))
        .route("/api/cameras/{id}/snapshot", get(handlers::cameras::snapshot))
        .route("/api/cameras/{id}/photo", post(handlers::cameras::take_photo))
        .route("/api/cameras/{id}/record", post(handlers::cameras::start_record))
        .route("/api/cameras/{id}/stop", post(handlers::cameras::stop_record))
        .route("/api/printing/scan/devices", get(handlers::printing::scan_devices))
        .route("/api/printing/scan/options", get(handlers::printing::scan_options))
        .route("/api/printing/scan/pages", post(handlers::printing::scan_page))
        .route("/api/printing/scan/sessions/{id}", get(handlers::printing::get_scan_session).delete(handlers::printing::delete_scan_session))
        .route("/api/printing/scan/sessions/{id}/pages/{n}", get(handlers::printing::scan_page_image).delete(handlers::printing::delete_scan_page))
        .route("/api/printing/scan/sessions/{id}/download", get(handlers::printing::download_scan))
        .route("/api/printing/scan/sessions/{id}/save", post(handlers::printing::save_scan))
        // Duplex manual
        .route("/api/printing/duplex/prepare", post(handlers::printing::duplex_prepare))
        .route("/api/printing/duplex/print", post(handlers::printing::duplex_print_step))
        .route("/api/printing/duplex/{temp_id}", delete(handlers::printing::duplex_cleanup))
        // Notifications (Telegram)
        .route("/api/notifications/telegram", get(handlers::notifications::get_config))
        .route("/api/notifications/telegram/token", post(handlers::notifications::set_bot_token))
        .route("/api/notifications/telegram/token", delete(handlers::notifications::delete_bot_token))
        .route("/api/notifications/telegram/chat/{chat_id}", delete(handlers::notifications::delete_chat))
        .route("/api/notifications/telegram/chat/{chat_id}/role", post(handlers::notifications::set_chat_role))
        .route("/api/notifications/telegram/test", post(handlers::notifications::send_test))
        .route("/api/notifications/schedule", post(handlers::notifications::set_schedule))
        // Tasks & Projects
        .route("/api/projects", get(handlers::tasks::list_projects))
        .route("/api/projects", post(handlers::tasks::create_project))
        .route("/api/projects/{id}", put(handlers::tasks::update_project))
        .route("/api/projects/{id}", delete(handlers::tasks::delete_project))
        .route("/api/tasks", get(handlers::tasks::list_tasks))
        .route("/api/tasks", post(handlers::tasks::create_task))
        .route("/api/tasks/{id}", put(handlers::tasks::update_task))
        .route("/api/tasks/{id}", delete(handlers::tasks::delete_task))
        .route("/api/tasks/{id}/confirm", post(handlers::tasks::confirm_task))
        .route("/api/tasks/{id}/reject", post(handlers::tasks::reject_task))
        .route("/api/tasks/{id}/done", post(handlers::tasks::done_task))
        .route("/api/tasks/{id}/schedule", post(handlers::tasks::schedule_task))
        // Calendar Events
        .route("/api/events", get(handlers::tasks::list_events))
        .route("/api/events", post(handlers::tasks::create_event))
        .route("/api/events/{id}", delete(handlers::tasks::delete_event))
        .route("/api/events/{id}", put(handlers::tasks::update_event))
        .route("/api/events/{id}/accept", post(handlers::tasks::accept_event))
        .route("/api/events/{id}/decline", post(handlers::tasks::decline_event))
        .route("/api/events/categories", get(handlers::tasks::list_categories))
        .route("/api/events/categories", post(handlers::tasks::create_category))
        .route("/api/events/categories/{id}", delete(handlers::tasks::delete_category))
        .route("/api/events/categories/{id}", put(handlers::tasks::update_category))
        // Inventory
        .route("/api/inventory/categories", get(handlers::inventory::list_categories))
        .route("/api/inventory/categories", post(handlers::inventory::create_category))
        .route("/api/inventory/categories/{id}", put(handlers::inventory::update_category))
        .route("/api/inventory/categories/{id}", delete(handlers::inventory::delete_category))
        .route("/api/inventory/items", get(handlers::inventory::list_items))
        .route("/api/inventory/items", post(handlers::inventory::create_item))
        .route("/api/inventory/items/{id}", put(handlers::inventory::update_item))
        .route("/api/inventory/items/{id}", delete(handlers::inventory::delete_item))
        // Inventario ampliado: prestamos, stock minimo y QR (handlers::inventory_loans)
        .route("/api/inventory/loans", get(handlers::inventory_loans::list_loans))
        .route("/api/inventory/loans/{id}/return", post(handlers::inventory_loans::return_loan))
        .route("/api/inventory/low-stock", get(handlers::inventory_loans::low_stock))
        // Reciclaje (handlers::recycling)
        .route("/api/inventory/recycling", get(handlers::recycling::summary).post(handlers::recycling::create))
        .route("/api/inventory/recycling/{id}", delete(handlers::recycling::delete))
        // Retazos (handlers::offcuts)
        .route("/api/inventory/offcuts", get(handlers::offcuts::list).post(handlers::offcuts::create))
        .route("/api/inventory/offcuts/{id}", delete(handlers::offcuts::delete))
        .route("/api/inventory/offcuts/{id}/take", post(handlers::offcuts::take))
        .route("/api/inventory/offcuts/{id}/photo", get(handlers::offcuts::photo))
        .route("/api/inventory/items/{id}/loans", post(handlers::inventory_loans::create_loan))
        .route("/api/inventory/items/{id}/qr", get(handlers::inventory_loans::item_qr))
        .route("/api/inventory/print-history", get(handlers::inventory::list_print_history))
        .route("/api/inventory/print-history", post(handlers::inventory::add_print_history))
        .route("/api/inventory/print-history/{id}", delete(handlers::inventory::delete_print_history))
        // Maquinas (catalogo con QR, reservas y fallas)
        .route("/api/machines", get(handlers::machines::list_machines))
        .route("/api/machines", post(handlers::machines::create_machine))
        .route("/api/machines/bookings", get(handlers::machines::list_bookings))
        .route("/api/machines/bookings/{id}/cancel", post(handlers::machines::cancel_booking))
        .route("/api/machines/bookings/{id}/approve", post(handlers::machines::approve_booking))
        .route("/api/machines/bookings/{id}/reject", post(handlers::machines::reject_booking))
        .route("/api/machines/photos/{id}", get(handlers::machines::get_photo))
        .route("/api/machines/faults/{id}/resolve", post(handlers::machines::resolve_fault))
        .route("/api/machines/certifications", get(handlers::machine_certs::list_all))
        // Parametros de corte colaborativos (handlers::cut_params)
        .route("/api/machines/cut-params", get(handlers::cut_params::list))
        .route("/api/machines/cut-params/{id}", put(handlers::cut_params::update).delete(handlers::cut_params::delete))
        .route("/api/machines/cut-params/{id}/vote", post(handlers::cut_params::vote))
        .route("/api/machines/{id}/cut-params", post(handlers::cut_params::create))
        // Mantenimiento y calibracion (handlers::machine_maintenance)
        .route("/api/machines/maintenance", get(handlers::machine_maintenance::list_all))
        .route("/api/machines/maintenance/tasks/{id}", put(handlers::machine_maintenance::update_task).delete(handlers::machine_maintenance::delete_task))
        .route("/api/machines/{id}/maintenance", get(handlers::machine_maintenance::get_overview))
        .route("/api/machines/{id}/maintenance/tasks", post(handlers::machine_maintenance::create_task))
        .route("/api/machines/{id}/maintenance/log", post(handlers::machine_maintenance::add_log))
        .route("/api/machines/{id}/usage", put(handlers::machine_maintenance::set_usage).get(handlers::machine_usage::list_usage))
        // Sesiones de uso real (handlers::machine_usage)
        .route("/api/machines/usage/report", get(handlers::machine_usage::report))
        .route("/api/machines/usage/{sid}/stop", post(handlers::machine_usage::stop_usage))
        .route("/api/machines/{id}/usage/start", post(handlers::machine_usage::start_usage))
        .route("/api/machines/{id}", get(handlers::machines::get_machine))
        .route("/api/machines/{id}", put(handlers::machines::update_machine))
        .route("/api/machines/{id}", delete(handlers::machines::delete_machine))
        .route("/api/machines/{id}/photo", post(handlers::machines::set_photo))
        .route("/api/machines/{id}/qr", get(handlers::machines::machine_qr))
        .route("/api/machines/{id}/bookings", post(handlers::machines::create_booking))
        .route("/api/machines/{id}/faults", post(handlers::machines::report_fault))
        .route("/api/machines/{id}/certifications", get(handlers::machine_certs::list_for_machine))
        .route("/api/machines/{id}/certifications", post(handlers::machine_certs::grant))
        .route("/api/machines/{id}/certifications/request", post(handlers::machine_certs::request))
        .route("/api/machines/{id}/certifications/{username}", delete(handlers::machine_certs::revoke))
        // Seguridad laboral (handlers::safety)
        .route("/api/safety/presence", get(handlers::presence::overview))
        .route("/api/safety/presence/in", post(handlers::presence::check_in))
        .route("/api/safety/presence/out", post(handlers::presence::check_out))
        .route("/api/safety/presence/visitor", post(handlers::presence::visitor_in))
        .route("/api/safety/presence/history", get(handlers::presence::history))
        .route("/api/safety/presence/qr", get(handlers::presence::door_qr))
        .route("/api/safety/presence/{id}/out", post(handlers::presence::mark_out))
        .route("/api/safety/summary", get(handlers::safety::summary))
        .route("/api/safety/incidents", get(handlers::safety::list_incidents).post(handlers::safety::report_incident))
        .route("/api/safety/incidents/{id}", put(handlers::safety::update_incident))
        .route("/api/safety/incidents/{id}/photo", get(handlers::safety::get_incident_photo))
        .route("/api/safety/trainings", get(handlers::safety::list_trainings).post(handlers::safety::create_training))
        .route("/api/safety/trainings/mine", get(handlers::safety::my_trainings))
        .route("/api/safety/trainings/{id}", put(handlers::safety::update_training).delete(handlers::safety::delete_training))
        .route("/api/safety/records", get(handlers::safety::list_records).post(handlers::safety::grant_record))
        .route("/api/safety/records/{training_id}/{username}", delete(handlers::safety::revoke_record))
        .route("/api/safety/sheets", get(handlers::safety::list_sheets).post(handlers::safety::create_sheet))
        .route("/api/safety/sheets/{id}", put(handlers::safety::update_sheet).delete(handlers::safety::delete_sheet))
        .route("/api/safety/sheets/{id}/file", get(handlers::safety::get_sheet_file))
        // Pantalla del laboratorio (handlers::display): admin y datos publicos por token
        .route("/api/display/screens", get(handlers::display::list_screens).post(handlers::display::create_screen))
        .route("/api/display/screens/{token}", put(handlers::display::update_screen).delete(handlers::display::delete_screen))
        .route("/api/pantalla/{token}", get(handlers::display::display_data))
        // Niveles de acceso: privado / con autorizacion / publico (handlers::access)
        .route("/api/access", get(handlers::access::get_access).put(handlers::access::set_access))
        .route("/api/access/levels", get(handlers::access::get_levels))
        .route("/api/access/grants", post(handlers::access::add_grant))
        .route("/api/access/grants/{id}", delete(handlers::access::delete_grant))
        .route("/api/shared", get(handlers::access::list_shared))
        .route("/api/shared/view", get(handlers::access::view_shared))
        .route("/api/shared/download", get(handlers::access::download_shared))
        .route("/api/public/{token}", get(handlers::access::view_public))
        .route("/api/public/{token}/download", get(handlers::access::download_public))
        // Plazos
        .route("/api/deadlines", get(handlers::deadlines::list_deadlines))
        .route("/api/deadlines", post(handlers::deadlines::create_deadline))
        .route("/api/deadlines/{id}", put(handlers::deadlines::update_deadline))
        .route("/api/deadlines/{id}", delete(handlers::deadlines::delete_deadline))
        .route("/api/deadlines/{id}/done", post(handlers::deadlines::set_done))
        // Portfolio
        // Talleres: inscripcion, asistencia y certificados (handlers::workshops)
        .route("/api/portfolio/taller/{token}", get(handlers::workshops::public_info).post(handlers::workshops::public_enroll))
        .route("/api/portfolio/certificado/{code}", get(handlers::workshops::public_certificate))
        .route("/api/portfolio/{id}/workshop", get(handlers::workshops::get_workshop).put(handlers::workshops::put_workshop))
        .route("/api/portfolio/{id}/workshop/enroll", post(handlers::workshops::enroll_self).delete(handlers::workshops::cancel_self))
        .route("/api/portfolio/{id}/workshop/my-certificate", post(handlers::workshops::my_certificate))
        .route("/api/portfolio/{id}/workshop/export.csv", get(handlers::workshops::export_csv))
        .route("/api/portfolio/{id}/workshop/registrations/{rid}/attendance", put(handlers::workshops::set_attendance))
        .route("/api/portfolio/{id}/workshop/registrations/{rid}/cancel", post(handlers::workshops::cancel_registration))
        .route("/api/portfolio/{id}/workshop/registrations/{rid}/certificate", post(handlers::workshops::issue_certificate))
        .route("/api/portfolio", get(handlers::portfolio::list_entries))
        .route("/api/portfolio", post(handlers::portfolio::create_entry))
        .route("/api/portfolio/{id}", put(handlers::portfolio::update_entry))
        .route("/api/portfolio/{id}", delete(handlers::portfolio::delete_entry))
        .route("/api/portfolio/{id}/requirements/{req_id}/toggle", post(handlers::portfolio::toggle_requirement))
        .route("/api/portfolio/{id}/milestones/{mil_id}/toggle", post(handlers::portfolio::toggle_milestone))
        // File sharing
        .route("/api/shares", get(handlers::extras::list_shares))
        .route("/api/shares", post(handlers::extras::create_share))
        .route("/api/shares/{token}", delete(handlers::extras::delete_share))
        .route("/api/share/{token}", get(handlers::extras::download_share))
        // Download from URL
        .route("/api/download-url", post(handlers::extras::download_url))
        // Notes
        .route("/api/notes", get(handlers::extras::list_notes))
        .route("/api/notes", post(handlers::extras::create_note))
        .route("/api/notes/{id}", put(handlers::extras::update_note))
        .route("/api/notes/{id}", delete(handlers::extras::delete_note))
        // Email / IMAP
        .route("/api/email/account", post(handlers::email::configure_account))
        .route("/api/email/account", delete(handlers::email::delete_account))
        .route("/api/email/inbox", get(handlers::email::get_inbox))
        .route("/api/email/check", post(handlers::email::check_now))
        .route("/api/email/classify/{uid}", post(handlers::email::classify_email))
        .route("/api/email/to-task/{uid}", post(handlers::email::email_to_task))
        .route("/api/email/account", get(handlers::email::get_account))
        .route("/api/email/oauth/microsoft/config", get(handlers::email::ms_get_config).put(handlers::email::ms_set_config))
        .route("/api/email/oauth/microsoft/start", post(handlers::email::ms_start))
        .route("/api/email/oauth/microsoft/status", get(handlers::email::ms_status))
        .route("/api/email/proposals", get(handlers::email::list_proposals))
        .route("/api/email/proposals/{id}/approve", post(handlers::email::approve_proposal_handler))
        .route("/api/email/proposals/{id}/dismiss", post(handlers::email::dismiss_proposal_handler))
        .route("/api/ai/config", get(ai::get_config).put(ai::set_config))
        .route("/api/ai/test", post(ai::test_config))
        .route("/api/ai/models", post(ai::list_models))
        .route("/api/files/upload/chunked", post(handlers::uploads::init))
        .route("/api/files/upload/chunked/{id}", put(handlers::uploads::chunk).delete(handlers::uploads::abort))
        .route("/api/files/upload/chunked/{id}/complete", post(handlers::uploads::complete))
        .route("/api/auth/passkey/register/options", post(handlers::passkeys::register_options))
        .route("/api/auth/passkey/register", post(handlers::passkeys::register))
        .route("/api/auth/passkey/login/options", post(handlers::passkeys::login_options))
        .route("/api/auth/passkey/login", post(handlers::passkeys::login))
        .route("/api/auth/passkeys", get(handlers::passkeys::list))
        .route("/api/auth/passkeys/{id}", delete(handlers::passkeys::delete))
        .route("/api/auth/preferences", get(handlers::preferences::get).put(handlers::preferences::put))
        .route("/api/auth/device-tokens", get(handlers::device_tokens::list).post(handlers::device_tokens::create))
        .route("/api/auth/device-tokens/me", get(handlers::device_tokens::me).delete(handlers::device_tokens::revoke_self))
        .route("/api/auth/device-tokens/{id}", delete(handlers::device_tokens::delete))
        .route("/api/bridge", get(bridge::get_bridge).delete(bridge::unlink_bridge))
        .route("/api/bridge/link", post(bridge::link_bridge))
        .route("/api/bridge/enabled", put(bridge::set_bridge_enabled))
        .route("/api/bridge/package", get(bridge::download_package))
        .route("/api/bridge/update", post(bridge::update_bridge))
        .route("/api/live/poll", get(events::events_poll))
        .route("/api/live/notices", get(events::notices_poll))
        .route("/api/email/filters", get(handlers::email::list_filters))
        .route("/api/email/filters", post(handlers::email::add_filter))
        .route("/api/email/filters/{pattern}", delete(handlers::email::delete_filter))
        // User Reports
        .route("/api/reports/config", get(handlers::reports::get_reports_config))
        .route("/api/reports/config", post(handlers::reports::set_reports_config))
        .route("/api/reports", get(handlers::reports::list_reports))
        .route("/api/reports", post(handlers::reports::create_report))
        .route("/api/reports/mine", get(handlers::reports::my_reports))
        .route("/api/reports/{id}", put(handlers::reports::respond_report))
        .route("/api/reports/{id}", delete(handlers::reports::delete_report))
        // Sensores
        .route("/api/sensors/devices", get(handlers::sensors::list_devices))
        .route("/api/sensors/devices", post(handlers::sensors::register_device))
        .route("/api/sensors/devices/{id}", delete(handlers::sensors::delete_device))
        .route("/api/sensors/devices/{id}/status", put(handlers::sensors::update_device_status))
        .route("/api/sensors/devices/{id}/name", put(handlers::sensors::update_device_name))
        .route("/api/sensors/devices/{id}/readings", get(handlers::sensors::get_readings))
        .route("/api/sensors/devices/{id}/export", get(handlers::sensor_export::export_csv))
        .route("/api/sensors/devices/{id}/report", get(handlers::sensor_export::report))
        .route("/api/sensors/data", post(handlers::sensors::ingest_data))
        .route("/api/sensors/latest", get(handlers::sensors::get_latest))
        // Alarmas criticas con escalamiento (handlers::sensor_incidents)
        .route("/api/sensors/incidents", get(handlers::sensor_incidents::list))
        .route("/api/sensors/incidents/{id}/ack", post(handlers::sensor_incidents::ack_web))
        .route("/api/sensors/alerts", get(handlers::sensors::list_alerts))
        .route("/api/sensors/alerts", post(handlers::sensors::create_alert))
        .route("/api/sensors/alerts/{id}", put(handlers::sensors::update_alert))
        .route("/api/sensors/alerts/{id}", delete(handlers::sensors::delete_alert))
        .route("/api/sensors/receiver/config", post(handlers::sensors::configure_receiver))
        .route("/api/sensors/receiver/status", get(handlers::sensors::receiver_status))
        .route("/api/sensors/devices/{id}/token", post(handlers::sensors::create_device_token))
        .route("/api/sensors/devices/{id}/token", delete(handlers::sensors::delete_device_token))
        .route("/api/sensors/security", get(handlers::sensors::get_security))
        .route("/api/sensors/security", put(handlers::sensors::set_security))
        // Finanzas y Transparencia: cada parte declara sus rutas en su archivo
        .merge(handlers::finance::routes())
        .merge(handlers::transparency::routes())
}

#[cfg(test)]
mod tests {
    #[test]
    fn rutas_sin_conflictos() {
        let _ = super::api_routes();
    }
}

#[cfg(test)]
mod integration_tests;
