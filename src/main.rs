use std::io::Read;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};

use active_push::app::{App, Boot};
use active_push::{admin, db, logging, probe, public_router, server, tls};

#[derive(Parser)]
#[command(
    name = "active-push",
    version,
    about = "ActivePush - Exchange ActiveSync server for IMAP/SMTP/CalDAV/CardDAV"
)]
struct Cli {
    /// Data directory (SQLite database).
    #[arg(
        long,
        env = "ACTIVE_PUSH_DATA_DIR",
        default_value = "/var/lib/active-push",
        global = true
    )]
    data_dir: PathBuf,
    /// Device facing listener (put nginx/RustProxy in front of it).
    #[arg(
        long,
        env = "ACTIVE_PUSH_EAS_LISTEN",
        default_value = "127.0.0.1:8081",
        global = true
    )]
    eas_listen: SocketAddr,
    /// Administration panel listener.
    #[arg(
        long,
        env = "ACTIVE_PUSH_ADMIN_LISTEN",
        default_value = "127.0.0.1:9091",
        global = true
    )]
    admin_listen: SocketAddr,
    /// Allow the panel to listen on a non-loopback address.
    #[arg(long, env = "ACTIVE_PUSH_ALLOW_REMOTE_ADMIN", global = true)]
    allow_remote_admin: bool,
    /// Optional TLS for the panel (PEM files).
    #[arg(long, env = "ACTIVE_PUSH_ADMIN_TLS_CERT", global = true)]
    admin_tls_cert: Option<String>,
    #[arg(long, env = "ACTIVE_PUSH_ADMIN_TLS_KEY", global = true)]
    admin_tls_key: Option<String>,
    /// Optional TLS for the ActiveSync listener (normally TLS ends at the reverse proxy).
    #[arg(long, env = "ACTIVE_PUSH_EAS_TLS_CERT", global = true)]
    eas_tls_cert: Option<String>,
    #[arg(long, env = "ACTIVE_PUSH_EAS_TLS_KEY", global = true)]
    eas_tls_key: Option<String>,
    /// JSON log output (for journald/ELK).
    #[arg(long, env = "ACTIVE_PUSH_LOG_JSON", global = true)]
    log_json: bool,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the server (default).
    Serve,
    /// Administrator management.
    Admin {
        #[command(subcommand)]
        cmd: AdminCmd,
    },
    /// Settings import/export.
    Config {
        #[command(subcommand)]
        cmd: ConfigCmd,
    },
    /// Device management (z-push-admin equivalents).
    Device {
        #[command(subcommand)]
        cmd: DeviceCmd,
    },
    /// ActiveSync smoke test against a running server.
    Probe {
        #[arg(long)]
        url: String,
        #[arg(long)]
        user: String,
        /// Read the password from this environment variable (otherwise prompt).
        #[arg(long)]
        password_env: Option<String>,
        #[arg(long)]
        insecure: bool,
        /// Device id used for the test partnership.
        #[arg(long, default_value = "probe0000000001")]
        device_id: String,
        #[arg(long, default_value = "ActivePushProbe")]
        device_type: String,
        /// Model reported via DeviceInformation.
        #[arg(long, default_value = "ActivePush probe")]
        model: String,
    },
}

#[derive(Subcommand)]
enum AdminCmd {
    /// Print a one-time setup token (valid 1 hour) for creating the first admin in the panel.
    SetupToken,
    /// Create the first administrator (password is prompted).
    Init {
        #[arg(long)]
        username: String,
    },
    /// Reset an administrator password and revoke all sessions.
    ResetPassword {
        #[arg(long)]
        username: Option<String>,
    },
    /// Switch off two-factor login (lost phone) and revoke all sessions.
    DisableTotp {
        #[arg(long)]
        username: String,
    },
    /// Revoke all panel sessions.
    LogoutAll,
    Status,
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Print current settings as JSON (secrets redacted unless --with-secrets).
    Get {
        #[arg(long)]
        with_secrets: bool,
    },
    /// Validate and store settings from a JSON file ("-" = stdin). A running server picks
    /// them up on restart; use the panel for live changes.
    Apply { file: String },
    /// Validate a JSON settings file without storing it.
    Validate { file: String },
}

#[derive(Subcommand)]
enum DeviceCmd {
    List,
    /// Request a remote wipe.
    Wipe {
        id: i64,
    },
    /// Forget all sync states (device resynchronises everything).
    Resync {
        id: i64,
    },
    Remove {
        id: i64,
    },
    Block {
        id: i64,
    },
    Unblock {
        id: i64,
    },
}

fn read_password(prompt: &str) -> Result<String> {
    let p1 = rpassword::prompt_password(prompt)?;
    let p2 = rpassword::prompt_password("Repeat password: ")?;
    if p1 != p2 {
        bail!("passwords do not match");
    }
    Ok(p1)
}

fn read_file(f: &str) -> Result<String> {
    if f == "-" {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s)?;
        Ok(s)
    } else {
        std::fs::read_to_string(f).with_context(|| format!("read {f}"))
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(run(cli))
}

async fn run(cli: Cli) -> Result<()> {
    let ring = logging::LogRing::new(2000);
    let cmd = cli.cmd.unwrap_or(Cmd::Serve);
    if matches!(cmd, Cmd::Serve) {
        logging::init(ring.clone(), cli.log_json);
    } else {
        // CLI commands: quiet logging to stderr
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new(
                std::env::var("RUST_LOG").unwrap_or_else(|_| "warn".into()),
            ))
            .with_writer(std::io::stderr)
            .try_init();
    }
    if let Cmd::Probe {
        url,
        user,
        password_env,
        insecure,
        device_id,
        device_type,
        model,
    } = &cmd
    {
        let pass = match password_env {
            Some(v) => {
                std::env::var(v).with_context(|| format!("environment variable {v} not set"))?
            }
            None => rpassword::prompt_password("Password: ")?,
        };
        return probe::run(url, user, &pass, *insecure, device_id, device_type, model).await;
    }
    let boot = Boot {
        data_dir: cli.data_dir.clone(),
        eas_listen: cli.eas_listen,
        admin_listen: cli.admin_listen,
        allow_remote_admin: cli.allow_remote_admin,
        admin_tls: cli.admin_tls_cert.clone().zip(cli.admin_tls_key.clone()),
        eas_tls: cli.eas_tls_cert.clone().zip(cli.eas_tls_key.clone()),
    };
    check_data_dir_owner(&boot.data_dir)?;
    let app = App::new(boot, ring).await?;
    match cmd {
        Cmd::Serve => serve(app).await,
        Cmd::Admin { cmd } => match cmd {
            AdminCmd::SetupToken => {
                let t = admin::cli_setup_token(&app).await?;
                println!("{t}");
                eprintln!("One-time setup token (valid 60 minutes). Open the panel and paste it to create the administrator.");
                Ok(())
            }
            AdminCmd::Init { username } => {
                let pw = read_password("New administrator password (min. 12 characters): ")?;
                admin::cli_init(&app, &username, &pw).await?;
                println!("Administrator {username} created.");
                Ok(())
            }
            AdminCmd::ResetPassword { username } => {
                let pw = read_password("New password (min. 12 characters): ")?;
                let u = admin::cli_reset_password(&app, username.as_deref(), &pw).await?;
                println!("Password for {u} changed; all panel sessions were revoked.");
                Ok(())
            }
            AdminCmd::DisableTotp { username } => {
                admin::cli_disable_totp(&app, &username).await?;
                println!("Two-factor login of {username} switched off; sessions were revoked.");
                Ok(())
            }
            AdminCmd::LogoutAll => {
                let n = admin::cli_logout_all(&app).await?;
                println!("{n} session(s) revoked.");
                Ok(())
            }
            AdminCmd::Status => {
                println!("{}", admin::cli_status(&app).await?);
                Ok(())
            }
        },
        Cmd::Config { cmd } => match cmd {
            ConfigCmd::Get { with_secrets } => {
                let s = app.settings();
                let v = if with_secrets {
                    serde_json::to_value(&*s)?
                } else {
                    s.redacted()
                };
                println!("{}", serde_json::to_string_pretty(&v)?);
                Ok(())
            }
            ConfigCmd::Apply { file } => {
                let v: serde_json::Value = serde_json::from_str(&read_file(&file)?)?;
                let s = app
                    .settings()
                    .merge_update(v)
                    .map_err(|e| anyhow::anyhow!(e))?;
                let rev = app.update_settings(s).await?;
                db::audit(
                    &app.db,
                    "cli",
                    "settings_saved",
                    "",
                    "cli",
                    &format!("revision {rev}"),
                )
                .await;
                println!("Settings stored and applied live (revision {rev}).");
                Ok(())
            }
            ConfigCmd::Validate { file } => {
                let v: serde_json::Value = serde_json::from_str(&read_file(&file)?)?;
                app.settings()
                    .merge_update(v)
                    .map_err(|e| anyhow::anyhow!(e))?;
                println!("Settings are valid.");
                Ok(())
            }
        },
        Cmd::Device { cmd } => {
            match cmd {
                DeviceCmd::List => {
                    println!(
                        "{:>5}  {:<28} {:<16} {:<30} {:<19} STATE",
                        "ID", "USER", "TYPE", "DEVICE ID", "LAST SEEN"
                    );
                    for d in db::device_list(&app.db).await? {
                        let state = if d.blocked == 1 {
                            "blocked"
                        } else if d.wipe_status == db::WIPE_WIPED {
                            "wiped"
                        } else if d.wipe_status >= db::WIPE_PENDING {
                            "wipe pending"
                        } else if d.approved == 0 {
                            "awaiting approval"
                        } else {
                            "ok"
                        };
                        println!(
                            "{:>5}  {:<28} {:<16} {:<30} {:<19} {state}",
                            d.id,
                            d.username,
                            d.device_type,
                            d.device_id,
                            active_push::util::format_ts(d.last_seen)
                        );
                    }
                }
                DeviceCmd::Wipe { id } => {
                    db::device_request_wipe(&app.db, id, "cli", false).await?;
                    db::audit(&app.db, "cli", "device_wipe", &id.to_string(), "cli", "").await;
                    println!("Remote wipe requested for device {id}; it is executed on the next device connection.");
                }
                DeviceCmd::Resync { id } => {
                    db::device_reset_states(&app.db, id).await?;
                    println!("States of device {id} removed.");
                }
                DeviceCmd::Remove { id } => {
                    db::device_delete(&app.db, id).await?;
                    println!("Device {id} removed.");
                }
                DeviceCmd::Block { id } => {
                    db::device_set_field(&app.db, id, db::DeviceField::Blocked, Some(1), None)
                        .await?;
                    println!("Device {id} blocked.");
                }
                DeviceCmd::Unblock { id } => {
                    db::device_set_field(&app.db, id, db::DeviceField::Blocked, Some(0), None)
                        .await?;
                    println!("Device {id} unblocked.");
                }
            }
            Ok(())
        }
        Cmd::Probe { .. } => unreachable!(),
    }
}

/// Refuse to touch a data directory owned by another user (e.g. `active-push admin …` run as
/// root against the service's /var/lib/active-push would leave root-owned database files).
fn check_data_dir_owner(dir: &std::path::Path) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let Ok(meta) = std::fs::metadata(dir) else {
            return Ok(());
        };
        let euid = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines().find(|l| l.starts_with("Uid:")).and_then(|l| {
                    l.split_whitespace()
                        .nth(2)
                        .and_then(|v| v.parse::<u32>().ok())
                })
            });
        if let Some(euid) = euid {
            if euid != meta.uid() && std::env::var("ACTIVE_PUSH_ALLOW_FOREIGN_DATA_DIR").is_err() {
                bail!(
                    "{} belongs to uid {}, but this command runs as uid {euid}.\nRun it as the service user, e.g.: sudo -u active-push active-push …",
                    dir.display(),
                    meta.uid()
                );
            }
        }
    }
    Ok(())
}

async fn serve(app: Arc<App>) -> Result<()> {
    let boot = app.boot.clone();
    if !boot.admin_listen.ip().is_loopback() && !boot.allow_remote_admin {
        bail!(
            "refusing to expose the admin panel on {} - use a loopback address, an SSH tunnel/reverse proxy, or pass --allow-remote-admin",
            boot.admin_listen
        );
    }
    if !boot.eas_listen.ip().is_loopback() && boot.eas_tls.is_none() {
        tracing::warn!(
            "ActiveSync listens on {} without TLS - passwords are readable on that network; use a TLS reverse proxy on a loopback or private address, or ACTIVE_PUSH_EAS_TLS_CERT/KEY",
            boot.eas_listen
        );
    }
    let admin_tls = match &boot.admin_tls {
        Some((c, k)) => Some(tls::server_config(c, k)?),
        None => None,
    };
    let eas_tls = match &boot.eas_tls {
        Some((c, k)) => Some(tls::server_config(c, k)?),
        None => None,
    };
    let eas_l = tokio::net::TcpListener::bind(boot.eas_listen)
        .await
        .with_context(|| format!("bind ActiveSync listener {}", boot.eas_listen))?;
    let adm_l = tokio::net::TcpListener::bind(boot.admin_listen)
        .await
        .with_context(|| format!("bind admin listener {}", boot.admin_listen))?;
    let s = app.settings();
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        eas = %boot.eas_listen,
        panel = %boot.admin_listen,
        imap = %format!("{}:{}", s.imap.host, s.imap.port),
        caldav = s.caldav.enabled,
        carddav = s.carddav.enabled,
        "ActivePush started"
    );
    for b in s.insecure_backends() {
        tracing::warn!("passwords are sent unprotected to {b}");
    }
    let has_admin: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM admins")
        .fetch_one(&app.db)
        .await?;
    if has_admin == 0 {
        tracing::warn!(
            "no administrator yet - run `active-push admin setup-token` and open the panel"
        );
    }

    // background housekeeping
    let bg = app.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        let mut n: u64 = 0;
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = bg.shutdown.cancelled() => break,
            }
            n += 1;
            let s = bg.settings();
            bg.pool
                .evict_idle(Duration::from_secs(s.imap.pool_idle_secs));
            bg.auth.housekeeping();
            bg.metrics.prune();
            if n.is_multiple_of(5) {
                bg.metrics.flush_hour(&bg.db).await;
            }
            if n % 60 == 1 {
                if let Err(e) = db::housekeeping(&bg.db, &s).await {
                    tracing::warn!("housekeeping failed: {e:#}");
                }
            }
        }
    });

    let shutdown = app.shutdown.clone();
    let eas = tokio::spawn(server::serve(
        "activesync",
        eas_l,
        public_router(app.clone()),
        eas_tls,
        shutdown.clone(),
        20_000,
    ));
    let adm = tokio::spawn(server::serve(
        "panel",
        adm_l,
        admin::router(app.clone()),
        admin_tls,
        shutdown.clone(),
        256,
    ));

    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
    tracing::info!("shutdown requested");
    shutdown.cancel();
    let _ = tokio::join!(eas, adm);
    app.metrics.flush_hour(&app.db).await;
    app.db.close().await;
    tracing::info!("bye");
    Ok(())
}
