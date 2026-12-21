use crate::error::Error;
use anyhow::{Context, Result, anyhow};
use auth::AuthSession;
use axum::{
    RequestPartsExt, Router,
    extract::{FromRef, FromRequestParts, MatchedPath, State, rejection::MatchedPathRejection},
    http::{HeaderMap, HeaderValue, Method, Request, request::Parts},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use axum_login::{
    AuthManagerLayerBuilder,
    tower_sessions::{Expiry, SessionManagerLayer},
};
use axum_prometheus::{PrometheusMetricLayer, metrics_exporter_prometheus::PrometheusHandle};
use axum_template::engine::Engine;
use clap::Parser;
use minijinja::{Environment, context};
use state::{AppState, SharedState};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, LazyLock},
};
use time::Duration;
use tokio::net::TcpListener;
use tower::ServiceBuilder;
use tower_http::{
    ServiceBuilderExt,
    request_id::{MakeRequestId, RequestId},
    services::ServeDir,
    trace::{DefaultMakeSpan, DefaultOnResponse, TraceLayer},
};
use tower_sessions_sqlx_store::SqliteStore;
use tracing::{debug, info, trace, warn};
use tracing_subscriber::filter::EnvFilter;
use uuid::Uuid;

mod auth;
mod config;
mod email;
mod error;
mod html;
mod state;
mod util;

// Because minijinja loads an entire folder, we need to remove the `/` prefix
// and add a `.html.j2` suffix. We can implement our own custom key extractor that
// transform the key
pub(crate) struct TemplateKey(pub(crate) String);

impl<S> FromRequestParts<S> for TemplateKey
where
    AppState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = MatchedPathRejection;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let state = AppState::from_ref(state);
        let mp = parts.extract::<MatchedPath>().await?;
        let prefix = state.config.public_address.path();

        Ok(TemplateKey(path_to_template_key(
            prefix,
            mp.as_str(),
            &parts.method,
        )))
    }
}

fn path_to_template_key(prefix: &str, path: &str, method: &Method) -> String {
    // Cargo doesn't allow `:` as a file name
    let mut key: String = path
        .trim_start_matches(prefix)
        .trim_start_matches('/')
        .chars()
        .map(|c| match c {
            ':' => '@',
            '/' => '_',
            _ => c,
        })
        .collect();

    if key.is_empty() {
        key = "_INDEX".to_string();
    }
    if method != Method::GET {
        key.push_str(&format!("-{method}"));
    }
    key.push_str(".html.j2");
    key
}

#[derive(Parser, Debug)]
#[command(author, version, about)]
pub(crate) struct Cli {
    #[arg(
        long,
        help = "The path to a configuration directory. This directory should contain at minimum a 'config.yaml' file which defines a set of runtime environments."
    )]
    pub(crate) configdir: Option<PathBuf>,
    #[arg(
        long,
        help = "The path to a data directory. This directory should the data files (html templates, static files, etc) needed to run the web application."
    )]
    pub(crate) datadir: Option<PathBuf>,
    #[arg(
        long,
        required_unless_present("list_envs"),
        help = "The name of the runtime environment to execute. This should be the name of an environment defined in 'config.yaml'"
    )]
    pub(crate) env: Option<String>,
    #[arg(
        long,
        conflicts_with("env"),
        help = "shows all valid values for the --env option"
    )]
    pub(crate) list_envs: bool,
    #[arg(long, help = "Only serve the app unencrypted with http")]
    pub(crate) nohttps: bool,
}

#[derive(Clone, Default)]
struct MakeRequestUuid;

impl MakeRequestId for MakeRequestUuid {
    fn make_request_id<B>(&mut self, _: &Request<B>) -> Option<RequestId> {
        let uuidstr = Uuid::new_v4().to_string();
        let headerval = HeaderValue::from_str(&uuidstr).ok()?;
        Some(RequestId::new(headerval))
    }
}

fn template_engine<'source, T>(
    template_dir: T,
    app_prefix: String,
    production_env: bool,
) -> Engine<minijinja::Environment<'source>>
where
    T: AsRef<std::path::Path>,
{
    let mut jinja = Environment::new();
    jinja.set_loader(minijinja::path_loader(template_dir));

    jinja.add_filter("append_query_param", util::append_query_param);
    jinja.add_filter("idfmt", util::format_id_number);
    let app_prefix_clone = app_prefix.clone();
    jinja.add_filter("markdown", move |value: Option<&str>| -> minijinja::Value {
        util::markdown(value, &app_prefix_clone)
    });
    jinja.add_filter("qtyfmt", util::format_quantity);

    jinja.add_global("production_environment", production_env);
    jinja.add_global("app_prefix", app_prefix.trim_end_matches('/'));
    minijinja_contrib::add_to_environment(&mut jinja);

    Engine::from(jinja)
}

static PROMETHEUS_PAIR: LazyLock<(PrometheusMetricLayer, PrometheusHandle)> =
    LazyLock::new(PrometheusMetricLayer::pair);

async fn app(shared_state: AppState) -> Result<(Router, Router)> {
    trace!("Creating session layer");
    let session_store = SqliteStore::new(shared_state.db.pool().clone());
    session_store.migrate().await?;
    let session_layer = SessionManagerLayer::new(session_store)
        .with_secure(true)
        .with_expiry(Expiry::OnInactivity(Duration::days(7)));

    trace!("Creating auth backend");
    let auth_backend = auth::SqliteAuthBackend::new(shared_state.db.clone());
    let auth_layer = AuthManagerLayerBuilder::new(auth_backend, session_layer).build();

    trace!("Creating routers");
    let static_path = shared_state.datadir.join("static");
    if !static_path.join("js").exists() {
        return Err(Error::Environment(format!("The `js` directory does not exist in `{static_path:?}`. You may need to install javascript packages (with e.g. `yarn install`) and copy them to the correct location.")).into());
    }

    let (prometheus_layer, metric_handle) = PROMETHEUS_PAIR.clone();
    let metrics_app =
        Router::new().route("/metrics", get(|| async move { metric_handle.render() }));

    let html_router =
        html::router(shared_state.clone()).nest_service("/static", ServeDir::new(static_path));
    let html_app = match shared_state.config.prefix() {
        Some(prefix) => {
            debug!("mounting html app under prefix '{prefix}'");
            let prefix_clone = prefix.to_string();
            async fn root_redirect(p: String) -> impl IntoResponse {
                Redirect::permanent(&p)
            }

            Router::new()
                .route("/", get(|| root_redirect(prefix_clone)))
                .nest(prefix, html_router)
        }
        None => html_router,
    };
    let html_app = html_app
        .layer(
            ServiceBuilder::new()
                .set_x_request_id(MakeRequestUuid)
                .layer(
                    TraceLayer::new_for_http()
                        .make_span_with(DefaultMakeSpan::new().include_headers(true))
                        .on_response(DefaultOnResponse::new().include_headers(true)),
                )
                .propagate_x_request_id()
                .layer(tower_http::csrf::CsrfLayer::new())
                .layer(auth_layer)
                .layer(middleware::from_fn_with_state(
                    shared_state.clone(),
                    error_mapper,
                ))
                .layer(prometheus_layer),
        )
        .with_state(shared_state);

    Ok((html_app, metrics_app))
}

fn config_dir() -> Result<PathBuf> {
    let dirs = directories::ProjectDirs::from("org", "quotidian", "seedweb").ok_or_else(|| {
        Error::Environment("Failed to determine base directories for configuration".to_string())
    })?;

    let testdir = dirs.config_dir();
    debug!(?testdir, "checking config dir");
    if testdir.exists() {
        return Ok(testdir.to_path_buf());
    }
    debug!("config dir {testdir:?} doesn't exist. trying fallback");

    // on unix, fall back to  systemwide config dir
    #[cfg(unix)]
    {
        let fallback = PathBuf::from("/etc/seedweb");
        if fallback.exists() {
            return Ok(fallback);
        }
        warn!("config dir {fallback:?} doesn't exist")
    }
    Err(anyhow!("Couldn't determine config directory"))
}

fn data_dir() -> Result<PathBuf> {
    debug!("checking if we're running from the git checkout");
    let local_data_dir = PathBuf::from("./web");
    if local_data_dir.exists()
        && local_data_dir.join("static").exists()
        && local_data_dir.join("templates").exists()
    {
        return Ok(local_data_dir.canonicalize()?);
    }
    let dirs = directories::ProjectDirs::from("org", "quotidian", "seedweb").ok_or_else(|| {
        Error::Environment("Failed to determine base directories for configuration".to_string())
    })?;
    let testdir = dirs.data_dir();
    debug!(?testdir, "checking data dir");
    if testdir.exists() {
        return Ok(testdir.to_path_buf());
    }
    debug!("data dir {testdir:?} doesn't exist. trying fallback");
    // on unix, fall back to system data dir
    #[cfg(unix)]
    {
        let fallback = PathBuf::from("/usr/share/seedweb");
        if fallback.exists() {
            return Ok(fallback);
        }
        warn!("data dir {fallback:?} doesn't exist")
    }
    Err(anyhow!("Couldn't determine data directory"))
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_env("SEEDWEB_LOG"))
        .init();

    let args = Cli::parse();
    let configdir = match args.configdir {
        Some(dir) => dir,
        None => config_dir()?,
    };
    debug!(?configdir, "Configuration directory");
    let datadir = match args.datadir {
        Some(dir) => dir,
        None => data_dir()?,
    };
    debug!(?datadir, "Data directory");

    let configfile = configdir.join("config.yaml");
    let configyaml = tokio::fs::read_to_string(&configfile)
        .await
        .with_context(|| format!("Couldn't read configuration file {:?}", configfile))?;
    let mut configs: HashMap<String, config::EnvConfig> = serde_yaml::from_str(&configyaml)?;

    if args.list_envs {
        for key in configs.keys() {
            println!("{key}");
        }
        return Ok(());
    }

    let envarg = args.env.as_ref().expect("'env' argument required");
    let mut env = configs.remove(envarg).ok_or_else(|| {
        anyhow!(
            "Unknown environment '{}'. Possible values: {}",
            envarg,
            configs.keys().cloned().collect::<Vec<_>>().join(", ")
        )
    })?;
    // we want to fail early if the config isn't valid or the password can't be read
    env.init()?;
    info!(envarg, ?env);
    let listen = env.listen.clone();
    let metrics_listen = env.metrics.clone();

    let (app, metrics) = app(Arc::new(SharedState::new(envarg, env, datadir).await?)).await?;

    debug!("app listening on port {}", listen.port);
    let listener = TcpListener::bind((listen.host, listen.port)).await?;
    let app_future =
        axum::serve(listener, app.into_make_service()).with_graceful_shutdown(shutdown_signal());

    if let Some(metrics_listen) = metrics_listen {
        debug!("metrics listening on port {}", metrics_listen.port);
        let metrics_listener =
            TcpListener::bind((metrics_listen.host.as_str(), metrics_listen.port)).await?;

        let (first, second) = tokio::join!(
            app_future,
            axum::serve(metrics_listener, metrics.into_make_service())
                .with_graceful_shutdown(shutdown_signal())
        );
        first.and(second)?;
    } else {
        app_future.await?;
    }
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::*;
        signal(SignalKind::terminate())
            .expect("failed to install signal handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

async fn error_mapper(
    State(app): State<AppState>,
    auth: AuthSession,
    headers: HeaderMap,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    let is_htmx = headers.get("HX-Request").is_some();
    let response = next.run(request).await;

    let server_error = response.extensions().get::<Arc<Error>>();
    let client_status = server_error.map(|se| se.as_ref().to_client_status());

    let user = auth.user().await;
    let error_response = client_status.map(|(status_code, client_error)| {
        if is_htmx {
            // don't print out a fancy error page for HTMX since it will just get inserted inside a
            // section of the page and look weird.
            (
                status_code,
                [
                    ("HX-Retarget", "#flash-messages"),
                    ("HX-Reswap", "innerHTML"),
                ],
                app.render_flash_message(util::FlashMessage::Error(client_error)),
            )
                .into_response()
        } else {
            (
                status_code,
                app.render_template(
                    "_ERROR.html.j2",
                    context!(status_code => status_code.as_u16(),
                    status_reason => status_code.canonical_reason(),
                    client_error => client_error,
                    user => user,
                    request_id => headers.get("x-request-id").map(|h| h.to_str().unwrap_or("")),
                    ),
                ),
            )
                .into_response()
        }
    });

    error_response.unwrap_or(response)
}

#[cfg(test)]
async fn test_app(pool: sqlx::Pool<sqlx::Sqlite>) -> Result<((Router, AppState), Router)> {
    let state = Arc::new(SharedState::test(pool).await);
    app(state.clone())
        .await
        .map(|(main, metrics)| ((main, state), metrics))
}

#[test]
fn test_template_key() {
    const PREFIX: &str = "/PREFIX/";
    struct Case {
        path: String,
        method: Method,
        expected: &'static str,
    }
    let cases = [
        Case {
            path: "".to_owned(),
            method: Method::GET,
            expected: "_INDEX.html.j2",
        },
        Case {
            path: "/".to_owned(),
            method: Method::GET,
            expected: "_INDEX.html.j2",
        },
        Case {
            path: PREFIX.to_owned(),
            method: Method::GET,
            expected: "_INDEX.html.j2",
        },
        Case {
            path: PREFIX.to_owned() + "/foo",
            method: Method::GET,
            expected: "foo.html.j2",
        },
        Case {
            path: PREFIX.to_owned() + "foo",
            method: Method::GET,
            expected: "foo.html.j2",
        },
        Case {
            path: PREFIX.to_owned() + "foo/bar",
            method: Method::GET,
            expected: "foo_bar.html.j2",
        },
        Case {
            path: PREFIX.to_owned() + "foo/bar",
            method: Method::PUT,
            expected: "foo_bar-PUT.html.j2",
        },
        Case {
            path: PREFIX.to_owned() + "foo/{bar}",
            method: Method::GET,
            expected: "foo_{bar}.html.j2",
        },
        Case {
            path: PREFIX.to_owned() + "foo/{bar}",
            method: Method::PUT,
            expected: "foo_{bar}-PUT.html.j2",
        },
    ];
    for case in cases {
        assert_eq!(
            path_to_template_key(PREFIX, &case.path, &case.method),
            case.expected
        );
    }
}
