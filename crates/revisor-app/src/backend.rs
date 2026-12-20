//! Bridge between GPUI's executor and the tokio runtime that `revisor-core` needs.

use gpui_kit::http_client::{self, AsyncBody, HttpClient, Method, Response};
use gpui_kit::*;
use revisor_core::AppState;
use std::{future::Future, pin::Pin, sync::Arc};

pub struct Backend {
    runtime: tokio::runtime::Runtime,
    state: Arc<AppState>,
}

impl Global for Backend {}

pub fn init(cx: &mut App) {
    let runtime = tokio::runtime::Runtime::new().expect("Failed to start tokio runtime");
    let state = Arc::new(AppState::open().expect("Failed to initialize database"));
    let http = Attachments { inner: Arc::new(reqwest_client::ReqwestClient::new()), runtime: runtime.handle().clone(), state: state.clone() };
    cx.set_http_client(Arc::new(http));
    cx.set_global(Backend { runtime, state });
}

/// GPUI's HTTP client (`img(url)` in markdown). Private-repo GitHub files 404 without the
/// user's token, so fetch those through a signed link from the provider instead.
struct Attachments {
    inner: Arc<reqwest_client::ReqwestClient>,
    runtime: tokio::runtime::Handle,
    state: Arc<AppState>,
}

impl HttpClient for Attachments {
    fn user_agent(&self) -> Option<&http_client::http::HeaderValue> {
        self.inner.user_agent()
    }

    fn proxy(&self) -> Option<&http_client::Url> {
        self.inner.proxy()
    }

    fn send(
        &self,
        mut req: http_client::Request<AsyncBody>,
    ) -> Pin<Box<dyn Future<Output = http_client::Result<Response<AsyncBody>>> + Send>> {
        let url = req.uri().to_string();
        if req.method() != Method::GET || revisor_core::provider::github::private_url(&url).is_none() {
            return self.inner.send(req);
        }
        let state = self.state.clone();
        let signed = self.runtime.spawn(async move { state.provider().await?.resolve_attachment(&url).await.map_err(err) });
        let inner = self.inner.clone();
        Box::pin(async move {
            // Signed out or not found: try the plain URL, which works for public repos.
            if let Some(uri) = signed.await.ok().and_then(Result::ok).and_then(|s| s.parse().ok()) {
                *req.uri_mut() = uri;
            }
            inner.send(req).await
        })
    }
}

/// Run `f` on tokio. The returned future can be awaited on the GPUI side.
pub fn call<T, Fut>(
    cx: &App,
    f: impl FnOnce(Arc<AppState>) -> Fut,
) -> impl Future<Output = Result<T, String>> + 'static
where
    T: Send + 'static,
    Fut: Future<Output = Result<T, String>> + Send + 'static,
{
    let backend = cx.global::<Backend>();
    let handle = backend.runtime.spawn(f(backend.state.clone()));
    async move { handle.await.map_err(|e| e.to_string())? }
}

/// Like `call`, but stop the Tokio task when the GPUI caller drops its future.
pub fn call_cancellable<T, Fut>(
    cx: &App,
    f: impl FnOnce(Arc<AppState>) -> Fut,
) -> impl Future<Output = Result<T, String>> + 'static
where
    T: Send + 'static,
    Fut: Future<Output = Result<T, String>> + Send + 'static,
{
    struct AbortOnDrop(tokio::task::AbortHandle);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) { self.0.abort(); }
    }
    let backend = cx.global::<Backend>();
    let task = backend.runtime.spawn(f(backend.state.clone()));
    let guard = AbortOnDrop(task.abort_handle());
    async move {
        let result = task.await.map_err(|e| e.to_string())?;
        drop(guard);
        result
    }
}

/// Run `f` on tokio and wait for it. Startup only: it blocks the UI thread.
pub fn block_on<T, Fut>(cx: &App, f: impl FnOnce(Arc<AppState>) -> Fut) -> Result<T, String>
where
    Fut: Future<Output = Result<T, String>>,
{
    let backend = cx.global::<Backend>();
    backend.runtime.block_on(f(backend.state.clone()))
}

/// Run `f` on tokio, then hand the result to `done` on the view. Drop the task to ignore the result.
pub fn spawn<V: 'static, T, Fut>(
    window: &Window,
    cx: &mut Context<V>,
    f: impl FnOnce(Arc<AppState>) -> Fut,
    done: impl FnOnce(&mut V, Result<T, String>, &mut Window, &mut Context<V>) + 'static,
) -> Task<()>
where
    T: Send + 'static,
    Fut: Future<Output = Result<T, String>> + Send + 'static,
{
    let fut = call(cx, f);
    cx.spawn_in(window, async move |this, cx| {
        let result = fut.await;
        this.update_in(cx, |view, window, cx| {
            done(view, result, window, cx);
            cx.notify();
        })
        .ok();
    })
}

/// Error to string, for `map_err`.
pub fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}
