use std::time::Duration;

use axum::http::HeaderValue;
use tower_http::cors::{AllowHeaders, AllowMethods, AllowOrigin, Any, CorsLayer};

const ANY_ORIGIN: &str = "*";
const PREFLIGHT_KEPT: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, Clone, Default, clap::Args)]
pub struct CorsOrigins {
    /// An origin whose web pages may call this server from a browser, such as
    /// `https://app.example.com`, or `*` for any. Repeat it, or comma-separate
    /// it, for more. None by default: a browser then keeps the server's
    /// answers from every page served from another origin.
    #[arg(
        long = "cors-origin",
        env = "OG_CORS_ORIGINS",
        value_name = "ORIGIN",
        value_delimiter = ',',
        value_parser = origin
    )]
    cors_origins: Vec<HeaderValue>,
}

impl CorsOrigins {
    pub(crate) fn layer(&self) -> Option<CorsLayer> {
        if self.cors_origins.is_empty() {
            return None;
        }
        let allowed = if self.cors_origins.iter().any(|origin| origin == ANY_ORIGIN) {
            AllowOrigin::any()
        } else {
            AllowOrigin::list(self.cors_origins.clone())
        };
        Some(
            CorsLayer::new()
                .allow_origin(allowed)
                .allow_methods(AllowMethods::mirror_request())
                .allow_headers(AllowHeaders::mirror_request())
                .expose_headers(Any)
                .max_age(PREFLIGHT_KEPT),
        )
    }
}

fn origin(value: &str) -> Result<HeaderValue, String> {
    let origin = value
        .strip_suffix('/')
        .unwrap_or(value)
        .to_ascii_lowercase();
    let names_a_host = origin.split_once("://").is_some_and(|(scheme, host)| {
        !scheme.is_empty() && !host.is_empty() && !host.contains(['/', '?', '#', '@', ' ', '*'])
    });
    if origin != ANY_ORIGIN && !names_a_host {
        return Err(
            "must be * or a scheme and host with no path, such as https://app.example.com"
                .to_string(),
        );
    }
    HeaderValue::from_str(&origin).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use axum::http::{Request, Response};
    use tokio::{
        net::TcpListener,
        task::{JoinHandle, spawn_blocking},
    };
    use ureq::Body;

    use super::*;
    use crate::{
        http::{limits::Limits, server::router_tests::KING},
        runtime::{ServeOptions, serve_on},
        test_support::TempDir,
    };

    const APP: &str = "https://app.example.com";
    const LOOKUP: &str = "/geocode?q=10%20King%20Street";

    struct Served {
        address: SocketAddr,
        server: JoinHandle<Result<(), crate::error::Error>>,
        _jobs: TempDir,
    }

    impl Drop for Served {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    impl Served {
        async fn to(allowed: &[&str]) -> Self {
            let jobs = TempDir::new("cors");
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let address = listener.local_addr().expect("address");
            let options = ServeOptions {
                pack: KING.to_path_buf(),
                demo: None,
                bind: address,
                basemap: None,
                job_dir: Some(jobs.to_path_buf()),
                limits: Limits::PATIENT,
                hook_hosts: Vec::new(),
                public_url: None,
                cors: CorsOrigins {
                    cors_origins: allowed
                        .iter()
                        .map(|given| origin(given).expect("an origin"))
                        .collect(),
                },
                shutdown_timeout: Duration::ZERO,
            };
            Self {
                address,
                server: tokio::spawn(serve_on(listener, options)),
                _jobs: jobs,
            }
        }

        async fn ask(&self, method: &str, path: &str, headers: &[(&str, &str)]) -> Response<Body> {
            let mut request = Request::builder()
                .method(method)
                .uri(format!("http://{}{path}", self.address));
            for (name, value) in headers {
                request = request.header(*name, *value);
            }
            let request = request.body(()).expect("request");
            spawn_blocking(|| {
                ureq::Agent::config_builder()
                    .http_status_as_error(false)
                    .allow_non_standard_methods(true)
                    .build()
                    .new_agent()
                    .run(request)
                    .expect("answer")
            })
            .await
            .expect("asked")
        }
    }

    fn header<'a>(answer: &'a Response<Body>, name: &str) -> Option<&'a str> {
        answer
            .headers()
            .get(name)
            .map(|value| value.to_str().expect("text"))
    }

    #[tokio::test]
    async fn only_a_page_on_a_named_origin_reads_answers_and_errors() {
        let served = Served::to(&["http://localhost:5173", APP]).await;
        for (path, status) in [(LOOKUP, 200), ("/geocode?q=", 400)] {
            let answer = served.ask("GET", path, &[("origin", APP)]).await;
            assert_eq!(answer.status(), status);
            assert_eq!(header(&answer, "access-control-allow-origin"), Some(APP));
            assert_eq!(header(&answer, "access-control-expose-headers"), Some("*"));
        }
        let other = served
            .ask("GET", LOOKUP, &[("origin", "https://other.example.com")])
            .await;
        assert_eq!(header(&other, "access-control-allow-origin"), None);
    }

    #[tokio::test]
    async fn a_named_page_may_send_what_each_api_takes() {
        let served = Served::to(&[APP]).await;
        for (path, method, headers) in [
            ("/geocode", "QUERY", "content-type"),
            ("/jobs", "POST", "authorization,content-type,prefer"),
            (
                "/compat/google/v1/places:searchText",
                "POST",
                "content-type,x-goog-fieldmask",
            ),
        ] {
            let asked = [
                ("origin", APP),
                ("access-control-request-method", method),
                ("access-control-request-headers", headers),
            ];
            let answer = served.ask("OPTIONS", path, &asked).await;
            assert_eq!(answer.status(), 200, "{path}");
            for (name, value) in [
                ("access-control-allow-origin", APP),
                ("access-control-allow-methods", method),
                ("access-control-allow-headers", headers),
                ("access-control-max-age", "3600"),
            ] {
                assert_eq!(header(&answer, name), Some(value), "{path}");
            }
        }
    }

    #[tokio::test]
    async fn a_star_lets_any_page_in_and_no_option_lets_none_in() {
        for (allowed, told) in [(&["*"][..], Some("*")), (&[], None)] {
            let served = Served::to(allowed).await;
            let answer = served.ask("GET", LOOKUP, &[("origin", APP)]).await;
            assert_eq!(answer.status(), 200);
            assert_eq!(header(&answer, "access-control-allow-origin"), told);
            assert_eq!(header(&answer, "access-control-expose-headers"), told);
        }
    }

    #[test]
    fn an_origin_is_kept_as_a_browser_sends_it() {
        for (given, sent) in [
            ("https://app.example.com", "https://app.example.com"),
            ("https://App.Example.com/", "https://app.example.com"),
            ("http://localhost:5173", "http://localhost:5173"),
            ("capacitor://localhost", "capacitor://localhost"),
            ("*", "*"),
        ] {
            assert_eq!(
                origin(given).as_ref().map(HeaderValue::as_bytes),
                Ok(sent.as_bytes())
            );
        }
    }

    #[test]
    fn a_value_no_browser_sends_as_an_origin_is_refused() {
        for refused in [
            "",
            "app.example.com",
            "://app.example.com",
            "https://",
            "https://app.example.com/map",
            "https://*.example.com",
            "https://app.example.com\n",
        ] {
            assert!(origin(refused).is_err(), "{refused:?}");
        }
    }
}
