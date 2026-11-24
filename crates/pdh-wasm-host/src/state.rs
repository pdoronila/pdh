use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures_util::FutureExt;

use pdh_kernel::{Context, ServiceName};
use pdh_wit::{host, types};
use serde_json::{Value, json};
use wasmtime::StoreLimits;
use wasmtime::component::{Accessor, HasSelf, ResourceTable};
use wasmtime_wasi::{WasiCtx, WasiCtxView, WasiView};
use wasmtime_wasi_http::{
    Error as HttpError, RequestOptions, WasiBody, WasiHttpCtx, WasiHttpCtxView, WasiHttpHooks,
    WasiHttpView,
};

use crate::caps::NetRule;
use crate::ssrf::{self, Resolver, SharedResolver, SystemResolver};

/// Per-store data for one plugin instance. Guest calls to `pdh:core/host`
/// land here and go through the plugin's kernel [`Context`].
pub(crate) struct HostState {
    pub(crate) ctx: Context,
    pub(crate) config: String,
    pub(crate) exec: bool,
    /// Seq of the event that caused the current call (e.g. `tool.call.started`);
    /// forwarded to nested `call-service` calls that don't set their own.
    pub(crate) cause: Option<u64>,
    /// The session's log, when the `log` capability is granted.
    pub(crate) log: Option<crate::SessionLog>,
    pub(crate) session: String,
    /// The session's workspace on the host (preopened as `/workspace` for
    /// plugins granted it; tools that exec there know it too).
    pub(crate) workspace: Option<String>,
    pub(crate) wasi: WasiCtx,
    pub(crate) http: WasiHttpCtx,
    pub(crate) http_gate: HttpGate,
    pub(crate) table: ResourceTable,
    pub(crate) limits: StoreLimits,
}

impl WasiView for HostState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

impl WasiHttpView for HostState {
    fn http(&mut self) -> WasiHttpCtxView<'_> {
        WasiHttpCtxView {
            ctx: &mut self.http,
            table: &mut self.table,
            hooks: &mut self.http_gate,
        }
    }
}

/// Lets outgoing HTTP through only to authorities the manifest's `net`
/// capability lists and, with `net_public_only`, only to public addresses
/// (see [`crate::ssrf`]).
pub(crate) struct HttpGate {
    rules: Arc<Vec<NetRule>>,
    public_only: bool,
    resolver: Arc<dyn Resolver>,
}

impl HttpGate {
    pub(crate) fn new(
        rules: Vec<NetRule>,
        public_only: bool,
        resolver: Option<SharedResolver>,
    ) -> Self {
        Self {
            rules: Arc::new(rules),
            public_only,
            resolver: resolver.map_or_else(|| Arc::new(SystemResolver) as _, |r| r.0),
        }
    }
}

type SendResult = Box<
    dyn Future<
            Output = Result<
                (
                    http::Response<WasiBody>,
                    Box<dyn Future<Output = Result<(), HttpError>> + Send>,
                ),
                HttpError,
            >,
        > + Send,
>;

impl WasiHttpHooks for HttpGate {
    fn send_request(
        &mut self,
        request: http::Request<WasiBody>,
        options: Option<RequestOptions>,
        fut: Box<dyn Future<Output = Result<(), HttpError>> + Send>,
    ) -> SendResult {
        drop(fut);
        let uri = request.uri();
        let https = uri.scheme_str() == Some("https");
        let port = uri.port_u16().unwrap_or(if https { 443 } else { 80 });
        let allowed = uri.host().is_some_and(|host| {
            self.rules
                .iter()
                .any(|rule| rule.matches_authority(host, port))
        });
        if !allowed {
            tracing::warn!(uri = %uri, "outgoing HTTP denied by capabilities");
            return Box::new(async { Err(HttpError::HttpRequestDenied) });
        }
        if self.public_only {
            // Resolve and check here, then connect to the address checked.
            let host = uri.host().unwrap_or_default().to_owned();
            let resolver = self.resolver.clone();
            return Box::new(async move {
                let addrs = ssrf::check(resolver.as_ref(), &host, port).await?;
                let (response, io) =
                    unpanic("HTTP client", ssrf::send_pinned(request, options, addrs)).await?;
                let response = response.map(http_body_util_boxed);
                let io = unpanic("HTTP connection", io);
                Ok((
                    response,
                    Box::new(io) as Box<dyn Future<Output = Result<(), HttpError>> + Send>,
                ))
            });
        }
        Box::new(async move {
            // A panic in the HTTP stack (e.g. TLS setup) becomes an error the
            // guest sees, instead of unwinding through the plugin's call.
            let (response, io) = unpanic(
                "HTTP client",
                wasmtime_wasi_http::default_send_request(request, options),
            )
            .await?;
            let response = response.map(http_body_util_boxed);
            let io = unpanic("HTTP connection", io);
            Ok((
                response,
                Box::new(io) as Box<dyn Future<Output = Result<(), HttpError>> + Send>,
            ))
        })
    }
}

/// `fut`, with a panic inside it turned into an `internal-error`.
async fn unpanic<T>(
    what: &'static str,
    fut: impl Future<Output = Result<T, HttpError>>,
) -> Result<T, HttpError> {
    AssertUnwindSafe(fut)
        .catch_unwind()
        .await
        .unwrap_or_else(|panic| {
            let msg = panic_message(panic.as_ref());
            tracing::error!(%msg, "{what} panicked");
            Err(HttpError::InternalError(Some(format!(
                "{what} panicked: {msg}"
            ))))
        })
}

/// The text of a panic payload (`&str` or `String`), if it has one.
fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_owned())
        .trim()
        .to_owned()
}

fn http_body_util_boxed<B>(body: B) -> WasiBody
where
    B: http_body::Body<Data = bytes::Bytes, Error = HttpError> + Send + 'static,
{
    http_body_util::BodyExt::boxed_unsync(body)
}

impl types::Host for HostState {}

impl host::Host for HostState {
    fn emit(&mut self, topic: String, payload: String) {
        // Guests promise JSON; keep a malformed payload visible rather than drop it.
        let payload = serde_json::from_str(&payload).unwrap_or(Value::String(payload));
        // Inside a caused call (a tool invocation, a service call with
        // `cause`), what the guest emits hangs off that event.
        let emitted = match self.cause {
            Some(cause) => self.ctx.emit_caused(&topic, payload, cause).map(|_| ()),
            None => self.ctx.emit(&topic, payload).map(|_| ()),
        };
        if let Err(error) = emitted {
            tracing::warn!(plugin = %self.ctx.plugin_id(), %topic, %error, "guest emit rejected");
        }
    }

    fn log(&mut self, level: String, msg: String) {
        let plugin = self.ctx.plugin_id();
        match level.as_str() {
            "error" => tracing::error!(%plugin, "{msg}"),
            "warn" => tracing::warn!(%plugin, "{msg}"),
            "debug" => tracing::debug!(%plugin, "{msg}"),
            "trace" => tracing::trace!(%plugin, "{msg}"),
            _ => tracing::info!(%plugin, "{msg}"),
        }
        if let Err(error) = self
            .ctx
            .emit("plugin.log", json!({ "level": level, "msg": msg }))
        {
            tracing::warn!(%plugin, %error, "could not log guest message");
        }
    }

    fn config(&mut self) -> String {
        self.config.clone()
    }

    fn emit_caused(
        &mut self,
        topic: String,
        payload: String,
        cause: Option<u64>,
    ) -> Result<u64, String> {
        let payload = serde_json::from_str(&payload).unwrap_or(Value::String(payload));
        match cause.or(self.cause) {
            Some(cause) => self.ctx.emit_caused(&topic, payload, cause),
            None => self.ctx.emit(&topic, payload),
        }
        .map_err(|e| e.to_string())
    }

    fn read_log(&mut self, after: Option<u64>, topics: Vec<String>) -> Result<String, String> {
        let log = self
            .log
            .as_ref()
            .ok_or("read-log needs the log capability (and a session)")?;
        let keep =
            |topic: &str| topics.is_empty() || topics.iter().any(|g| crate::ui::glob(g, topic));
        let read = log.0.read(after, &keep)?;
        let events: Vec<Value> = read
            .events
            .iter()
            .map(|e| {
                json!({ "seq": e.seq, "ts": e.ts, "topic": e.topic, "source": e.source.id,
                        "cause": e.cause, "payload": e.payload })
            })
            .collect();
        Ok(json!({ "events": events, "last": read.last }).to_string())
    }

    fn session_info(&mut self) -> String {
        let offset = chrono::Local::now().offset().local_minus_utc();
        json!({ "session": self.session, "utc_offset_s": offset, "workspace": self.workspace })
            .to_string()
    }
}

impl host::HostWithStore<HostState> for HasSelf<HostState> {
    /// Only services the manifest declares under `require`/`optional` are
    /// reachable (`Context::inject` enforces that); `exec@*` and `sandbox@*`
    /// additionally need the `exec` capability.
    async fn call_service(
        accessor: &Accessor<HostState, Self>,
        service: String,
        method: String,
        args: String,
    ) -> Result<String, String> {
        let (ctx, exec, cause) = accessor.with(|mut access| {
            let state = access.get();
            (state.ctx.clone(), state.exec, state.cause)
        });
        let name = ServiceName::new(service).map_err(|e| e.to_string())?;
        if !exec && (name.as_str().starts_with("exec@") || name.as_str().starts_with("sandbox@")) {
            return Err(format!("{name} needs the exec capability"));
        }
        let target = ctx
            .inject(&name)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("no provider for {name}"))?;
        let mut args: Value =
            serde_json::from_str(&args).map_err(|e| format!("args are not JSON: {e}"))?;
        if let (Some(cause), Some(obj)) = (cause, args.as_object_mut()) {
            obj.entry("cause").or_insert(cause.into());
        }
        let out = target
            .call(&method, args)
            .await
            .map_err(|e| e.to_string())?;
        Ok(out.to_string())
    }

    /// `call_service` to the `index`th provider of a collection.
    async fn call_service_at(
        accessor: &Accessor<HostState, Self>,
        service: String,
        index: u32,
        method: String,
        args: String,
    ) -> Result<String, String> {
        let (ctx, exec, cause) = accessor.with(|mut access| {
            let state = access.get();
            (state.ctx.clone(), state.exec, state.cause)
        });
        let name = ServiceName::new(service).map_err(|e| e.to_string())?;
        if !exec && (name.as_str().starts_with("exec@") || name.as_str().starts_with("sandbox@")) {
            return Err(format!("{name} needs the exec capability"));
        }
        let target = ctx
            .inject_all(&name)
            .map_err(|e| e.to_string())?
            .into_iter()
            .nth(index as usize)
            .ok_or_else(|| format!("no provider {index} of {name}"))?;
        let mut args: Value =
            serde_json::from_str(&args).map_err(|e| format!("args are not JSON: {e}"))?;
        if let (Some(cause), Some(obj)) = (cause, args.as_object_mut()) {
            obj.entry("cause").or_insert(cause.into());
        }
        let out = target
            .call(&method, args)
            .await
            .map_err(|e| e.to_string())?;
        Ok(out.to_string())
    }

    /// Like `call_service`, for every provider of a collection; the same
    /// `require`/`optional` and exec rules apply.
    async fn call_service_all(
        accessor: &Accessor<HostState, Self>,
        service: String,
        method: String,
        args: String,
    ) -> Vec<Result<String, String>> {
        let (ctx, exec, cause) = accessor.with(|mut access| {
            let state = access.get();
            (state.ctx.clone(), state.exec, state.cause)
        });
        let name = match ServiceName::new(service) {
            Ok(n) => n,
            Err(e) => return vec![Err(e.to_string())],
        };
        if !exec && (name.as_str().starts_with("exec@") || name.as_str().starts_with("sandbox@")) {
            return vec![Err(format!("{name} needs the exec capability"))];
        }
        let targets = match ctx.inject_all(&name) {
            Ok(t) => t,
            Err(e) => return vec![Err(e.to_string())],
        };
        let mut args: Value = match serde_json::from_str(&args) {
            Ok(a) => a,
            Err(e) => return vec![Err(format!("args are not JSON: {e}"))],
        };
        if let (Some(cause), Some(obj)) = (cause, args.as_object_mut()) {
            obj.entry("cause").or_insert(cause.into());
        }
        let mut out = Vec::with_capacity(targets.len());
        for target in targets {
            out.push(
                target
                    .call(&method, args.clone())
                    .await
                    .map(|v| v.to_string())
                    .map_err(|e| e.to_string()),
            );
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_panicking_http_stack_becomes_an_internal_error() {
        let ok = unpanic("HTTP client", async { Ok::<_, HttpError>(7) }).await;
        assert!(matches!(ok, Ok(7)));
        let panicked = unpanic("HTTP client", async {
            if true {
                panic!("no process-level CryptoProvider");
            }
            Ok::<u8, HttpError>(0)
        })
        .await;
        match panicked {
            Err(HttpError::InternalError(Some(msg))) => {
                assert_eq!(msg, "HTTP client panicked: no process-level CryptoProvider");
            }
            other => panic!("expected internal-error, got {other:?}"),
        }
    }

    use std::net::IpAddr;

    use http_body_util::BodyExt;

    use crate::ssrf::{ResolveFuture, Resolver};

    /// Resolves every name to one address.
    struct To(IpAddr);

    impl Resolver for To {
        fn resolve<'a>(&'a self, _: &'a str) -> ResolveFuture<'a> {
            let ip = self.0;
            Box::pin(async move { Ok(vec![ip]) })
        }
    }

    fn rules() -> Vec<NetRule> {
        vec![NetRule {
            host: None,
            ip: None,
            port: None,
        }]
    }

    async fn send(gate: &mut HttpGate, url: &str) -> Result<u16, String> {
        let request = http::Request::builder()
            .uri(url)
            .body(
                http_body_util::Empty::<bytes::Bytes>::new()
                    .map_err(|never| match never {})
                    .boxed_unsync(),
            )
            .expect("request");
        let fut: Box<dyn Future<Output = Result<(), HttpError>> + Send> =
            Box::new(async { Ok(()) });
        match Box::into_pin(gate.send_request(request, None, fut)).await {
            Ok((response, _)) => Ok(response.status().as_u16()),
            Err(HttpError::InternalError(Some(m))) => Err(m),
            Err(other) => Err(other.to_string()),
        }
    }

    fn public_only(resolves_to: &str) -> HttpGate {
        let ip = resolves_to.parse().expect("ip");
        HttpGate::new(rules(), true, Some(SharedResolver(Arc::new(To(ip)))))
    }

    #[tokio::test]
    async fn public_only_refuses_before_connecting() {
        // A public-looking name that resolves to loopback, and literals.
        let mut gate = public_only("127.0.0.1");
        for url in [
            "http://evil.test/",
            "http://[::1]:9/",
            "http://169.254.169.254/latest/meta-data",
            "http://10.1.2.3/",
            "http://[::ffff:10.0.0.1]/",
            "https://evil.test/x",
        ] {
            assert_eq!(
                send(&mut gate, url).await,
                Err("blocked: address is private".to_owned()),
                "{url}"
            );
        }
        let mut gate = public_only("::1");
        assert_eq!(
            send(&mut gate, "http://evil.test/").await,
            Err("blocked: address is private".to_owned())
        );
    }

    #[tokio::test]
    async fn private_net_lifts_the_check() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n")
                .await;
        });
        let caps = crate::Capabilities {
            net_public_only: true,
            ..Default::default()
        };
        let grants =
            crate::Grants::resolve(&caps, std::path::Path::new("/"), &[], &Default::default())
                .expect("grants");
        assert!(grants.net_public_only);
        let granted = grants.with_private_net(&caps, true);
        assert!(!granted.net_public_only);
        let mut gate = HttpGate::new(rules(), granted.net_public_only, None);
        assert_eq!(
            send(&mut gate, &format!("http://127.0.0.1:{port}/")).await,
            Ok(204)
        );
    }
}
