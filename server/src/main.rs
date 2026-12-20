use gwshell_login_server::{router, util, App, Config};
use std::collections::HashMap;
use std::sync::Arc;

#[tokio::main]
async fn main() {
    let env: HashMap<String, String> = std::env::vars().collect();
    let config = match Config::from_env(&env) {
        Ok(config) => config,
        Err(reason) => {
            eprintln!("configuration error: {reason}");
            std::process::exit(2);
        }
    };
    let listen = config.listen;
    let app = match App::new(config) {
        Ok(app) => Arc::new(app),
        Err(reason) => {
            eprintln!("cannot start: {reason}");
            std::process::exit(1);
        }
    };
    let sweeper = app.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            sweeper.sweep().await;
        }
    });
    let listener = match tokio::net::TcpListener::bind(listen).await {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("cannot listen on {listen}: {e}");
            std::process::exit(1);
        }
    };
    eprintln!("listening on {listen} (started {})", util::now());
    let served = axum::serve(
        listener,
        router(app).into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await;
    if let Err(e) = served {
        eprintln!("server error: {e}");
        std::process::exit(1);
    }
}
