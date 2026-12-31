use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};

use axum::{Router, handler::HandlerWithoutStateExt, middleware};
use tokio::net::TcpListener;
use tower_http::{
    compression::CompressionLayer,
    services::{ServeDir, ServeFile},
};

use crate::{
    compat,
    error::{Error, Result},
    http::{
        cors::CorsOrigins,
        jobs,
        limits::Limits,
        method, request_id,
        server::{AppState, native_router},
        shutdown::shutdown_signal,
    },
};

pub const DEFAULT_SHUTDOWN_TIMEOUT_SECS: u64 = 30;

#[derive(Debug, Clone)]
pub struct ServeOptions {
    pub pack: PathBuf,
    pub demo: Option<PathBuf>,
    pub bind: SocketAddr,
    pub basemap: Option<PathBuf>,
    pub job_dir: Option<PathBuf>,
    pub limits: Limits,
    pub hook_hosts: Vec<String>,
    pub public_url: Option<String>,
    pub cors: CorsOrigins,
    pub shutdown_timeout: Duration,
}

pub async fn serve(options: ServeOptions) -> Result<()> {
    let listener = TcpListener::bind(options.bind)
        .await
        .map_err(|source| Error::io_path("failed to bind", options.bind.to_string(), source))?;
    serve_on(listener, options).await
}

pub async fn serve_on(listener: TcpListener, options: ServeOptions) -> Result<()> {
    let address = listener.local_addr()?;
    let jobs_dir = options
        .job_dir
        .clone()
        .unwrap_or_else(|| jobs::default_dir(address.port()));
    let state = AppState::open(&options.pack, &jobs_dir, options.limits)?
        .with_hook_hosts(options.hook_hosts.clone())
        .with_public_url(options.public_url.clone());
    tokio::spawn(sweep_forever(state.clone()));
    let app = build_router(
        state.clone(),
        options.demo.as_deref(),
        options.basemap.as_deref(),
    );
    let app = match options.cors.layer() {
        Some(cors) => app.layer(cors),
        None => app,
    };
    println!("Serving {} at http://{address}", options.pack.display());
    run(
        listener,
        app,
        state,
        shutdown_signal(),
        options.shutdown_timeout,
    )
    .await
}

async fn sweep_forever(state: AppState) {
    let mut every = tokio::time::interval(Duration::from_secs(600));
    loop {
        every.tick().await;
        state.jobs().sweep();
        compat::here::sweep(&state).await;
        compat::precisely::sweep(&state);
    }
}

pub(crate) async fn run(
    listener: TcpListener,
    app: Router,
    state: AppState,
    stop: impl Future<Output = ()>,
    budget: Duration,
) -> Result<()> {
    let stopping = state.stopping().clone();
    let server = axum::serve(listener, app)
        .with_graceful_shutdown(stopping.clone().cancelled_owned())
        .into_future();
    tokio::pin!(server);
    tokio::select! {
        served = &mut server => return served.map_err(Error::from),
        () = stop => {}
    }
    eprintln!("Shutting down, for at most {} s", budget.as_secs());
    state.jobs().cancel_running();
    stopping.cancel();
    let stopped = tokio::time::timeout(budget, async {
        let served = (&mut server).await;
        state.jobs().stopped().await;
        served
    })
    .await;
    match stopped {
        Ok(served) => served.map_err(Error::from)?,
        Err(_) => eprintln!("Shutdown timeout reached; dropping what is still open"),
    }
    eprintln!("Stopped");
    Ok(())
}

pub(crate) fn build_router(state: AppState, demo: Option<&Path>, basemap: Option<&Path>) -> Router {
    let mut app = native_router(&state).merge(compat::router());

    match basemap {
        Some(basemap) if basemap.exists() => {
            app = app.route_service("/basemap.pmtiles", ServeFile::new(basemap));
            println!("Serving basemap {}", basemap.display());
        }
        Some(basemap) => eprintln!(
            "basemap {} not found; serving demo without a basemap",
            basemap.display()
        ),
        None => {}
    }

    let error_log = state.error_log().clone();
    let app = app.method_not_allowed_fallback(method::method_not_allowed);
    let app = match demo {
        Some(demo) => app.fallback_service(
            ServeDir::new(demo).not_found_service(method::not_found.into_service()),
        ),
        None => app.fallback(method::not_found),
    };
    app.layer(middleware::from_fn_with_state(
        error_log,
        request_id::propagate,
    ))
    .layer(CompressionLayer::new())
    .with_state(state)
}
