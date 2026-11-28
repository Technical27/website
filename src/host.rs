use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::extract::ConnectInfo;
use pin_project::pin_project;

use axum::body::Body;

use http::{HeaderValue, Request, Response, header};

use tower::{Layer, Service};

use tracing::{info, trace, warn};

use super::jail::JailFuture;
use super::{AppConfig, AppState};

#[pin_project(project = KindProj)]
enum Kind<F> {
    Normal(#[pin] F),
    Jail(#[pin] JailFuture),
}

#[pin_project]
pub struct ResponseFuture<F> {
    #[pin]
    inner: Kind<F>,
}

impl<F> ResponseFuture<F> {
    pub fn new_normal(fut: F) -> Self {
        Self {
            inner: Kind::Normal(fut),
        }
    }

    pub fn new_deny_file<P: AsRef<Path>>(path: P, req: Request<Body>) -> Self {
        Self {
            inner: Kind::Jail(JailFuture::new_deny_file(path, req)),
        }
    }

    pub fn new_deny_text() -> Self {
        Self {
            inner: Kind::Jail(JailFuture::new_deny_text()),
        }
    }

    pub fn new_deny() -> Self {
        Self {
            inner: Kind::Jail(JailFuture::new_deny()),
        }
    }
}

impl<F, E> Future for ResponseFuture<F>
where
    F: Future<Output = Result<Response<Body>, E>>,
{
    type Output = Result<Response<Body>, E>;

    fn poll(self: std::pin::Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.project().inner.project() {
            KindProj::Normal(fut) => fut.poll(cx),
            KindProj::Jail(fut) => fut.poll(cx).map(|x| Ok(x.unwrap())),
        }
    }
}

type TrackedHosts = Arc<RwLock<HashMap<IpAddr, (u8, Instant)>>>;

#[derive(Clone)]
pub struct HostCheck<S> {
    state: Arc<AppState>,
    tracked_hosts: TrackedHosts,
    config: AppConfig,
    inner: S,
}

impl<S> HostCheck<S> {
    pub fn new(
        inner: S,
        state: Arc<AppState>,
        config: AppConfig,
        tracked_hosts: TrackedHosts,
    ) -> Self {
        Self {
            inner,
            state,
            config,
            tracked_hosts,
        }
    }

    fn do_jail<F>(&self, req: Request<Body>) -> ResponseFuture<F> {
        match self.state.get_jail_file() {
            Some(path) => ResponseFuture::new_deny_file(path, req),
            None => ResponseFuture::new_deny_text(),
        }
    }

    fn parse_xff(&self, hdr: &HeaderValue) -> Option<IpAddr> {
        hdr.to_str().ok().and_then(|x| x.parse().ok())
    }
}

impl<S> Service<Request<Body>> for HostCheck<S>
where
    S: Service<Request<Body>, Response = Response<Body>>,
{
    type Response = Response<Body>;
    type Error = S::Error;
    type Future = ResponseFuture<S::Future>;

    fn call(&mut self, mut req: Request<Body>) -> Self::Future {
        let headers = req.headers();
        let path = req.uri().path();

        // just junk random images or various things with 418
        if path == "/favicon.ico" {
            trace!("favicon.ico, discarding");
            return ResponseFuture::new_deny();
        }

        // deny known plaintext files
        if path.ends_with(".env") || path.starts_with("/.env") {
            trace!("denying plaintext file {}", path);
            return ResponseFuture::new_deny_text();
        }

        if let Some(host) = headers.get(header::HOST) {
            let host = host.to_str().unwrap_or_default();

            if host != self.config.host {
                // skip over well-known and robots.txt because bots are supposed to read this one
                if !path.starts_with("/.well-known") && path != "/robots.txt" {
                    trace!("jail hit for path {}, host {}", path, host);
                    return self.do_jail(req);
                }
            }
        }

        // junk or weird paths to get around bad filtering (ironic being said here)
        if path.starts_with("//") {
            trace!("jail hit for malformed path {}", path);
            return self.do_jail(req);
        }

        // nice try but this isn't wordpress
        let lpath = path.to_ascii_lowercase();
        if lpath.starts_with("/wp") || lpath.ends_with(".php") || lpath.contains("wp-includes") {
            trace!("jail hit for wordpress requests path {}", path);
            return self.do_jail(req);
        }

        // generic paths
        if path.starts_with("/cgi-bin") || path.starts_with("/upload") || path.starts_with("/admin") || path.starts_with("/.git") {
            trace!("jail hit for common path {}", path);
            return self.do_jail(req);
        }

        // add on the correct host headers to an extension
        let addr = if self.config.rpoxy {
            if let Some(xff) = headers
                .get("X-Forwarded-For")
                .and_then(|x| self.parse_xff(x))
            {
                trace!("adding source ip from X-Forwarded-For: {}", xff);
                xff
            } else {
                warn!(
                    "unable to parse xff and is configured to be behind a reverse proxy, please check, denying request"
                );
                return ResponseFuture::new_deny_text();
            }
        } else if let Some(addr) = req
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|x| x.ip())
        {
            trace!("adding source ip from socket connection: {}", addr);
            addr
        } else {
            warn!("no ip could be extracted from socket, denying request");
            return ResponseFuture::new_deny_text();
        };

        // if self.tracked_hosts.get_mut(&addr).is_some() {}
        let count = {
            let hosts = self.tracked_hosts.read().unwrap();
            if let Some((count, time)) = hosts.get(&addr) {
                if *count > 2 && *time + Duration::from_mins(5) > Instant::now() {
                    info!("banned ip: count: {}, ip: {}", count, addr);
                    return self.do_jail(req);
                }

                *count
            } else {
                0
            }
        };

        // TODO: don't hardcode this
        if !path.starts_with("/static")
            && !path.starts_with("/.well-known/matrix")
            && !path.starts_with("/blog")
            && path != "/"
            && path != "/about"
            && path != "/.well-known/discord"
            && path != "/robots.txt"
            && path != "/jail"
            && path != "/contact"
            && path != "/i/am/very/smart"
        {
            info!("strange path request: {} from {}", path, addr);
            let mut hosts = self.tracked_hosts.write().unwrap();
            hosts.insert(addr, (count + 1, Instant::now()));
        } else {
            trace!("path request: {}", path);
            let mut hosts = self.tracked_hosts.write().unwrap();
            hosts.insert(addr, (0, Instant::now()));
        }

        req.extensions_mut().insert(addr);

        ResponseFuture::new_normal(self.inner.call(req))
    }

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }
}

#[derive(Clone)]
pub struct HostCheckLayer {
    state: Arc<AppState>,
    config: AppConfig,
    tracked_hosts: TrackedHosts,
}

impl HostCheckLayer {
    pub fn new(state: Arc<AppState>, config: AppConfig) -> Self {
        Self {
            state,
            config,
            tracked_hosts: Arc::new(RwLock::new(HashMap::new())),
        }
    }
}

impl<S> Layer<S> for HostCheckLayer {
    type Service = HostCheck<S>;

    fn layer(&self, inner: S) -> Self::Service {
        HostCheck::new(
            inner,
            self.state.clone(),
            self.config.clone(),
            self.tracked_hosts.clone(),
        )
    }
}
