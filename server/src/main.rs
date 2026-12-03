mod auth;
mod config;
mod db;
mod error;
mod permissions;
mod routes;
mod services;
mod state;
mod tasks;
mod telemetry;

use clap::{Parser, Subcommand};
use std::net::SocketAddr;
use tokio::sync::watch;

#[derive(Parser)]
#[command(name = "gdutnic-server", version = config::APP_VERSION)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the HTTP server (default)
    Serve,
    /// Initialize data directory and default files
    InitData,
    /// Verify database connectivity (used by docker-entrypoint.sh)
    CheckDatabase,
    /// Provision missing accounts from weekly roster
    ProvisionMembers,
    /// Grant full admin permissions to an existing member account
    GrantAdmin { username: String },
}

fn main() -> anyhow::Result<()> {
    let workers = config::recommended_worker_threads();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()?;

    rt.block_on(async_main(workers))
}

async fn async_main(workers: usize) -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "gdutnic_server=info,tower_http=warn".into()),
        )
        .init();

    let cli = Cli::parse();
    let cfg = config::AppConfig::load()?;

    match cli.command.unwrap_or(Commands::Serve) {
        Commands::InitData => {
            tracing::info!(data_dir = %cfg.data_dir.display(), "data directory initialized");
            Ok(())
        }
        Commands::CheckDatabase => {
            let pool = db::DbPool::connect(&cfg).await?;
            pool.health_check().await?;
            tracing::info!("database connection check passed");
            Ok(())
        }
        Commands::ProvisionMembers => {
            let pool = db::DbPool::connect(&cfg).await?;
            pool.init_schema(&cfg.root_dir).await?;
            let state = state::AppState::init(cfg, pool).await?;
            let roster = services::weekly::load_roster(&state.db, &state.cfg.data_dir).await?;
            let names = services::weekly::extract_roster_names(&roster);
            let created =
                services::member_store::create_missing_members(&state.db, &state.root_admin, &names)
                    .await?;
            tracing::info!(count = created.len(), "provisioned members from roster");
            Ok(())
        }
        Commands::GrantAdmin { username } => {
            let pool = db::DbPool::connect(&cfg).await?;
            pool.init_schema(&cfg.root_dir).await?;
            permissions::ensure_defaults(&pool).await?;
            let all: std::collections::HashSet<String> = permissions::ALL_PERMISSIONS
                .iter()
                .filter(|&&p| p != "settings")
                .map(|s| s.to_string())
                .collect();
            let encoded = permissions::encode_perms(&all);
            let grp = pool
                .fetch_optional("SELECT id FROM permission_groups WHERE name='管理员'", &[])
                .await?;
            let gid = if let Some(r) = grp {
                r.get_str("id")
            } else {
                let id = auth::random_hex(12);
                pool.execute(
                    "INSERT INTO permission_groups(id, name, permissions) VALUES(?, '管理员', ?)",
                    &[id.clone().into(), encoded.into()],
                )
                .await?;
                id
            };
            services::member_store::set_member_group(&pool, &username, &gid).await?;
            tracing::info!(username = %username, group_id = %gid, "granted full admin permissions");
            Ok(())
        }
        Commands::Serve => {
            let pool = db::DbPool::connect(&cfg).await?;
            pool.init_schema(&cfg.root_dir).await?;
            let bind_addr = format!("{}:{}", cfg.host, cfg.port);
            let state = state::AppState::init(cfg, pool).await?;
            let admin_slug = state.admin_path.load().clone();

            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            tasks::spawn_background_tasks(state.clone(), shutdown_rx);

            let app = routes::build_router(state);
            let listener = tokio::net::TcpListener::bind(&bind_addr).await?;
            tracing::info!(
                addr = %bind_addr,
                workers = workers,
                admin_url = format!("http://{bind_addr}/{admin_slug}"),
                version = config::APP_VERSION,
                "gdutnic-server started"
            );

            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(shutdown_signal(shutdown_tx))
            .await?;

            tracing::info!("gdutnic-server shut down cleanly");
            Ok(())
        }
    }
}

async fn shutdown_signal(shutdown_tx: watch::Sender<bool>) {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("received shutdown signal, draining in-flight requests...");
    let _ = shutdown_tx.send(true);
}
