//! Follows the ox service across a restart: a transport that turns a failed
//! attempt into one resolution of the service, so the next attempt finds it.
//!
//! The embedded TUI owns reconnection. When its event stream drops it asks its
//! transport to reconnect, and every request it makes goes through
//! [`Transport::send`]. Handing both to a plain HTTP transport leaves a dead
//! service dead — `Transport::reconnect` defaults to `false` — so this wrapper
//! resolves the service instead, which starts one when nothing answers.
//!
//! A failed request is never replayed: it may have been applied already, so only
//! the requests after it are retried. Neither is a resolved endpoint hot swapped
//! into request URLs: the service's address and password come from its
//! registration file, which a restart keeps, so a service that moved asks for a
//! client restart rather than being followed silently.

use std::sync::Arc;

use opencode_api::transport::BoxFuture;
use opencode_api::transport::Request;
use opencode_api::transport::Response;
use opencode_api::transport::Transport;

use crate::service::Endpoint;
use crate::service::ensure_service;

/// Resolves the service. A function pointer rather than a direct call, so the
/// resolve decision is testable without a service or a home directory.
type Ensure = fn() -> anyhow::Result<Endpoint>;

/// A transport that finds the service again after it stops answering.
pub(crate) struct Follow {
    inner: Arc<dyn Transport>,
    /// The endpoint this transport was built for. A resolution that disagrees
    /// with it means the service moved, which this transport cannot follow.
    endpoint: Endpoint,
    /// Held while the service is resolved, so concurrent failures start one
    /// service between them instead of racing.
    resolving: tokio::sync::Mutex<()>,
    ensure: Ensure,
}

impl Follow {
    /// The transport of a client that should keep the managed service alive:
    /// resolving goes through [`ensure_service`].
    pub(crate) fn new(inner: Arc<dyn Transport>, endpoint: Endpoint) -> Self {
        Self::with_ensure(inner, endpoint, ensure_service)
    }

    /// [`Follow::new`] with the resolution passed in, so tests need no service.
    fn with_ensure(inner: Arc<dyn Transport>, endpoint: Endpoint, ensure: Ensure) -> Self {
        Self {
            inner,
            endpoint,
            resolving: tokio::sync::Mutex::new(()),
            ensure,
        }
    }

    /// Finds the service once, for the requests that follow.
    ///
    /// `true` when the service is where this transport expects it; `false` when
    /// none could be resolved, or it is somewhere this client cannot follow.
    ///
    /// Resolving blocks — for as long as a service that had to be started takes
    /// to register — so it runs on a blocking thread: the caller is the TUI's
    /// event loop, which must keep running while a service starts.
    async fn resolve(&self) -> bool {
        let _resolving = self.resolving.lock().await;
        let ensure = self.ensure;
        match tokio::task::spawn_blocking(ensure).await {
            Ok(Ok(endpoint)) => {
                if endpoint.url == self.endpoint.url && endpoint.password == self.endpoint.password
                {
                    return true;
                }
                if endpoint.url == self.endpoint.url {
                    eprintln!(
                        "opencode: the service at {} now uses another password; restart the client to use it",
                        endpoint.url
                    );
                } else {
                    eprintln!(
                        "opencode: the service is now at {} instead of {}; restart the client to use it",
                        endpoint.url, self.endpoint.url
                    );
                }
                false
            }
            Ok(Err(error)) => {
                eprintln!("opencode: cannot resolve the service: {error:#}");
                false
            }
            Err(error) => {
                eprintln!("opencode: cannot resolve the service: {error}");
                false
            }
        }
    }
}

impl Transport for Follow {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, String>> {
        Box::pin(async move {
            // Forwarded once, and never replayed: a request that failed may have
            // been applied already, so the ones after it are what retry.
            let result = self.inner.send(request).await;
            // A transport error means nothing answered; a 401 means the service
            // that answered is not the one this client authenticated with.
            let failed = match &result {
                Ok(response) => response.status == 401,
                Err(_) => true,
            };
            if failed {
                eprintln!(
                    "opencode: the service at {} did not answer; resolving it for the requests that follow",
                    self.endpoint.url
                );
                self.resolve().await;
            }
            result
        })
    }

    fn reconnect(&self) -> BoxFuture<'_, bool> {
        // The event loop runs this between stream attempts, outside its connect
        // timeout, so waiting here for a service that has to start is intended.
        Box::pin(async move { self.resolve().await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A transport that never answers; the resolve decision is what is tested.
    struct Dead;

    impl Transport for Dead {
        fn send(&self, _request: Request) -> BoxFuture<'_, Result<Response, String>> {
            Box::pin(async { Err("no service answers".to_owned()) })
        }
    }

    /// A client's transport for an endpoint, resolving through `ensure`.
    fn follow(ensure: Ensure) -> Follow {
        Follow::with_ensure(
            Arc::new(Dead),
            Endpoint {
                url: "http://127.0.0.1:49374".to_owned(),
                password: "secret".to_owned(),
            },
            ensure,
        )
    }

    /// What the event loop gets from [`Transport::reconnect`].
    fn reconnect(follow: &Follow) -> bool {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("the test runtime must start")
            .block_on(follow.reconnect())
    }

    #[test]
    fn resolve_accepts_an_unchanged_endpoint() {
        let follow = follow(|| {
            Ok(Endpoint {
                url: "http://127.0.0.1:49374".to_owned(),
                password: "secret".to_owned(),
            })
        });

        assert!(
            reconnect(&follow),
            "a service at the address this client holds is the one to keep using"
        );
    }

    #[test]
    fn resolve_rejects_a_moved_endpoint() {
        let elsewhere = follow(|| {
            Ok(Endpoint {
                url: "http://127.0.0.1:49375".to_owned(),
                password: "secret".to_owned(),
            })
        });
        assert!(
            !reconnect(&elsewhere),
            "a service at another address is not hot swapped into a running client"
        );

        let other_password = follow(|| {
            Ok(Endpoint {
                url: "http://127.0.0.1:49374".to_owned(),
                password: "reissued".to_owned(),
            })
        });
        assert!(
            !reconnect(&other_password),
            "a service with another password is not hot swapped either"
        );
    }

    #[test]
    fn resolve_survives_ensure_failing() {
        let follow = follow(|| Err(anyhow::anyhow!("no ox service answered within 10s")));

        assert!(
            !reconnect(&follow),
            "a service that could not be resolved leaves the client where it was"
        );
    }
}
