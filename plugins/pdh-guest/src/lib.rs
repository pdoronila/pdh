//! Helpers shared by PDH guest plugins.
//!
//! - [`http::post`] / [`http::get`]: requests over `wasi:http` 0.3 with a
//!   streamed response body.
//!   The host only lets it through to authorities in the plugin's `net`
//!   capability.
//! - [`sse::Parser`]: incremental server-sent-events parsing.
//! - [`paths::localize`]: a tool input's `path` made relative to the
//!   workspace, accepting absolute paths inside it.

pub mod http {
    use wasip3::http::types::{ErrorCode, Fields, Method, Request, Response, Scheme};
    use wasip3::wit_bindgen::rt::async_support::StreamReader;
    use wasip3::{wit_future, wit_stream};

    /// A response whose body is still streaming in.
    pub struct Streaming {
        pub status: u16,
        /// Response headers, names lowercased.
        pub headers: Vec<(String, String)>,
        body: StreamReader<u8>,
        done: bool,
    }

    impl Streaming {
        /// The next piece of the body, or `None` at the end.
        pub async fn chunk(&mut self) -> Option<Vec<u8>> {
            if self.done {
                return None;
            }
            let (result, buf) = self.body.read(Vec::with_capacity(16 * 1024)).await;
            match result {
                wit_bindgen::StreamResult::Complete(_) if !buf.is_empty() => Some(buf),
                wit_bindgen::StreamResult::Complete(_) => Some(Vec::new()),
                _ => {
                    self.done = true;
                    (!buf.is_empty()).then_some(buf)
                }
            }
        }

        /// The rest of the body as text (for error responses).
        pub async fn text(mut self) -> String {
            let mut all = Vec::new();
            while let Some(chunk) = self.chunk().await {
                all.extend(chunk);
                if all.len() > 64 * 1024 {
                    break;
                }
            }
            String::from_utf8_lossy(&all).into_owned()
        }
    }

    /// `https://host[:port]/path` split for wasi:http.
    fn split(url: &str) -> Result<(Scheme, String, String), String> {
        let (scheme, rest) = if let Some(rest) = url.strip_prefix("https://") {
            (Scheme::Https, rest)
        } else if let Some(rest) = url.strip_prefix("http://") {
            (Scheme::Http, rest)
        } else {
            return Err(format!("unsupported URL {url}"));
        };
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        if authority.is_empty() {
            return Err(format!("URL {url} has no host"));
        }
        Ok((scheme, authority.to_owned(), path.to_owned()))
    }

    fn describe(e: ErrorCode) -> String {
        format!("{e:?}")
    }

    /// POSTs `body` and returns as soon as the response head arrives.
    pub async fn post(
        url: &str,
        headers: &[(String, String)],
        body: Vec<u8>,
    ) -> Result<Streaming, String> {
        request(Method::Post, url, headers, Some(body)).await
    }

    /// POSTs a JSON `body` and reads the answer (at most `cap` bytes) as JSON:
    /// `(status, body)`. A body that isn't JSON comes back as a string of its
    /// first 300 characters.
    pub async fn post_json(
        url: &str,
        headers: &[(String, String)],
        body: &serde_json::Value,
        cap: usize,
    ) -> Result<(u16, serde_json::Value), String> {
        let mut r = post(url, headers, body.to_string().into_bytes()).await?;
        let status = r.status;
        let mut bytes = Vec::new();
        while let Some(chunk) = r.chunk().await {
            bytes.extend(chunk);
            if bytes.len() > cap {
                break;
            }
        }
        let v = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            serde_json::Value::String(String::from_utf8_lossy(&bytes).chars().take(300).collect())
        });
        Ok((status, v))
    }

    /// GETs `url`; returns as soon as the response head arrives.
    pub async fn get(url: &str, headers: &[(String, String)]) -> Result<Streaming, String> {
        request(Method::Get, url, headers, None).await
    }

    /// The first value of response header `name` (lowercase).
    pub fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
        headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    async fn request(
        method: Method,
        url: &str,
        headers: &[(String, String)],
        body: Option<Vec<u8>>,
    ) -> Result<Streaming, String> {
        let (scheme, authority, path) = split(url)?;
        let entries: Vec<(String, Vec<u8>)> = headers
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.clone().into_bytes()))
            .collect();
        let fields = Fields::from_list(&entries).map_err(|e| format!("bad header: {e:?}"))?;
        let (trailers_tx, trailers_rx) =
            wit_future::new::<Result<Option<Fields>, ErrorCode>>(|| Ok(None));
        let (body_rx, body_tx) = match body {
            Some(bytes) => {
                let (tx, rx) = wit_stream::new::<u8>();
                (Some(rx), Some((tx, bytes)))
            }
            None => (None, None),
        };
        let (request, _sent) = Request::new(fields, body_rx, trailers_rx, None);
        request
            .set_method(&method)
            .map_err(|()| "bad method".to_owned())?;
        request
            .set_scheme(Some(&scheme))
            .map_err(|()| "bad scheme".to_owned())?;
        request
            .set_authority(Some(&authority))
            .map_err(|()| format!("bad authority {authority}"))?;
        request
            .set_path_with_query(Some(&path))
            .map_err(|()| format!("bad path {path}"))?;
        wit_bindgen::spawn_local(async move {
            if let Some((mut tx, bytes)) = body_tx {
                tx.write_all(bytes).await;
                drop(tx);
            }
            let _ = trailers_tx.write(Ok(None)).await;
        });
        let response = wasip3::http::client::send(request)
            .await
            .map_err(describe)?;
        let status = response.get_status_code();
        let headers = response
            .get_headers()
            .copy_all()
            .into_iter()
            .map(|(k, v)| {
                (
                    k.to_ascii_lowercase(),
                    String::from_utf8_lossy(&v).into_owned(),
                )
            })
            .collect();
        let (_res_tx, res_rx) = wit_future::new::<Result<(), ErrorCode>>(|| Ok(()));
        let (body, _trailers) = Response::consume_body(response, res_rx);
        Ok(Streaming {
            status,
            headers,
            body,
            done: false,
        })
    }
}

pub mod sse {
    /// One server-sent event.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Event {
        pub event: Option<String>,
        pub data: String,
    }

    /// Feeds bytes in, gets complete events out.
    #[derive(Default)]
    pub struct Parser {
        buf: String,
    }

    impl Parser {
        pub fn push(&mut self, bytes: &[u8]) -> Vec<Event> {
            self.buf.push_str(&String::from_utf8_lossy(bytes));
            self.buf = self.buf.replace("\r\n", "\n");
            let mut out = Vec::new();
            while let Some(end) = self.buf.find("\n\n") {
                let block: String = self.buf.drain(..end + 2).collect();
                let mut event = None;
                let mut data = Vec::new();
                for line in block.lines() {
                    if let Some(v) = line.strip_prefix("event:") {
                        event = Some(v.trim().to_owned());
                    } else if let Some(v) = line.strip_prefix("data:") {
                        data.push(v.strip_prefix(' ').unwrap_or(v).to_owned());
                    }
                }
                if event.is_some() || !data.is_empty() {
                    out.push(Event {
                        event,
                        data: data.join("\n"),
                    });
                }
            }
            out
        }
    }
}

pub mod paths {
    //! Workspace paths for tools whose files the host preopens at
    //! `/workspace`. Models often pass the absolute path they saw in a tool
    //! result or the prompt; those are fine when they point into the
    //! workspace, and get an error that says where the tools reach otherwise.

    use serde_json::Value;

    /// `path` relative to the workspace (`""` for its root). `workspace` is
    /// the host path (`host::session-info().workspace`), when known.
    pub fn in_workspace(path: &str, workspace: Option<&str>) -> Result<String, String> {
        let p = path.trim();
        let rel = if let Some(rest) = strip_dir(p, "/workspace") {
            rest
        } else if let Some(rest) = workspace.and_then(|w| strip_dir(p, w.trim_end_matches('/'))) {
            rest
        } else if p.starts_with('/') || p.starts_with('~') {
            let root = workspace.map_or_else(String::new, |w| format!(" ({w})"));
            return Err(format!(
                "{path} is outside this session's workspace{root}. These tools only reach the workspace; \
                 use a path relative to it. To change files in a worktree, run agent.run with `worktree` set to that worktree's path."
            ));
        } else {
            p
        };
        let mut rel = rel.trim_start_matches('/');
        while let Some(r) = rel.strip_prefix("./") {
            rel = r;
        }
        if rel.split('/').any(|seg| seg == "..") {
            return Err(format!(
                "{path}: use a path inside the workspace, without `..`"
            ));
        }
        Ok(if rel == "." {
            String::new()
        } else {
            rel.trim_end_matches('/').to_owned()
        })
    }

    fn strip_dir<'a>(path: &'a str, dir: &str) -> Option<&'a str> {
        if dir.is_empty() {
            return None;
        }
        match path.strip_prefix(dir)? {
            "" => Some(""),
            rest if rest.starts_with('/') => Some(rest),
            _ => None,
        }
    }

    /// Rewrites `input.path` (when it is a string) with [`in_workspace`].
    pub fn localize(input: &mut Value, workspace: Option<&str>) -> Result<(), String> {
        if let Some(p) = input.get("path").and_then(Value::as_str) {
            let rel = in_workspace(p, workspace)?;
            input["path"] = Value::String(rel);
        }
        Ok(())
    }

    /// The workspace's host path from a `session-info` result.
    pub fn workspace(session_info: &str) -> Option<String> {
        serde_json::from_str::<Value>(session_info)
            .ok()?
            .get("workspace")?
            .as_str()
            .map(str::to_owned)
    }

    #[cfg(test)]
    mod tests {
        #![allow(clippy::unwrap_used)]
        use super::*;

        const WS: Option<&str> = Some("/Users/me/.pdh/worktrees/ab12/pdh");

        #[test]
        fn absolute_paths_inside_the_workspace_become_relative() {
            assert_eq!(
                in_workspace("/Users/me/.pdh/worktrees/ab12/pdh/crates/a.rs", WS).unwrap(),
                "crates/a.rs"
            );
            assert_eq!(
                in_workspace("/Users/me/.pdh/worktrees/ab12/pdh", WS).unwrap(),
                ""
            );
            assert_eq!(
                in_workspace("/workspace/src/lib.rs", WS).unwrap(),
                "src/lib.rs"
            );
            assert_eq!(in_workspace("./src/", None).unwrap(), "src");
            assert_eq!(in_workspace(".", None).unwrap(), "");
            assert_eq!(in_workspace("src/lib.rs", WS).unwrap(), "src/lib.rs");
        }

        #[test]
        fn paths_elsewhere_say_where_the_tools_reach() {
            let e = in_workspace("/Users/me/git/pdh/src/a.rs", WS).unwrap_err();
            assert!(
                e.contains("outside this session's workspace (/Users/me/.pdh/worktrees/ab12/pdh)"),
                "{e}"
            );
            assert!(e.contains("agent.run"), "{e}");
            assert!(in_workspace("~/.pdh/x", WS).is_err());
            // A sibling folder that merely shares the prefix is outside.
            assert!(in_workspace("/Users/me/.pdh/worktrees/ab12/pdh-other/a", WS).is_err());
            assert!(in_workspace("src/../../etc", WS).is_err());
        }

        #[test]
        fn localize_rewrites_only_the_path() {
            let mut input = serde_json::json!({ "path": "/workspace/a.rs", "old": "/x" });
            localize(&mut input, None).unwrap();
            assert_eq!(input, serde_json::json!({ "path": "a.rs", "old": "/x" }));
            assert_eq!(
                workspace(r#"{"session":"s","workspace":"/w"}"#).as_deref(),
                Some("/w")
            );
        }
    }
}
