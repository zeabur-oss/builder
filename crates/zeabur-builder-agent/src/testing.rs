//! Test doubles: a temporary directory, a model API that replays responses, and a scripted
//! trial builder.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use rig_core::DynModel;
use rig_core::catalog::Catalog;
use rig_core::http_client::{
    Error, HeaderMap, HttpClientExt, LazyBody, MultipartForm, Request, Response, Result,
    StatusCode, StreamingResponse,
};
use rig_core::operation::Completion;
use rig_core::providers::registry::{ConnectOptions, ProviderId};

use crate::run::spec;
use crate::trial::{Attempt, TrialBuild};

static NEXT: AtomicU32 = AtomicU32::new(0);

/// A new empty directory.
#[derive(Debug)]
pub(crate) struct Dir(PathBuf);

impl Dir {
    pub(crate) fn new() -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("zeabur-builder-agent-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    /// Writes `text` to `relative`, creating its directories.
    pub(crate) fn write(&self, relative: &str, text: &str) {
        let path = self.0.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap_or_default();
    }
}

/// A model API that answers with prepared response bodies, in order, and keeps the requests.
#[derive(Debug, Clone, Default)]
pub(crate) struct Replay {
    responses: Arc<Mutex<VecDeque<String>>>,
    pub(crate) requests: Arc<Mutex<Vec<String>>>,
    /// The headers of each request.
    pub(crate) headers: Arc<Mutex<Vec<HeaderMap>>>,
}

impl Replay {
    pub(crate) fn new(responses: impl IntoIterator<Item = String>) -> Self {
        Self {
            responses: Arc::new(Mutex::new(responses.into_iter().collect())),
            requests: Arc::default(),
            headers: Arc::default(),
        }
    }

    /// A Claude model that sends through this replay.
    pub(crate) fn model(&self) -> DynModel<Completion> {
        self.anthropic("claude-opus-5-5")
    }

    /// Anthropic's `model`, connected as a run connects it, that sends through this replay.
    pub(crate) fn anthropic(&self, model: &str) -> DynModel<Completion> {
        let catalog = Catalog::builtin();
        let provider = ProviderId::catalog("anthropic").unwrap();
        catalog
            .connect_with(
                &spec(catalog, &provider, model),
                ConnectOptions::new().api_key("test").http(self.clone()),
            )
            .unwrap()
    }

    fn next(&self, body: &Bytes) -> Option<Bytes> {
        self.requests
            .lock()
            .unwrap()
            .push(String::from_utf8_lossy(body).into_owned());
        self.responses.lock().unwrap().pop_front().map(Bytes::from)
    }
}

impl HttpClientExt for Replay {
    fn send(
        &self,
        req: Request<Bytes>,
    ) -> impl Future<Output = Result<Response<LazyBody>>> + Send + 'static {
        self.headers.lock().unwrap().push(req.headers().clone());
        let reply = self.next(req.body());
        async move {
            let reply = reply.ok_or_else(|| {
                Error::non_success_with_details(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    HeaderMap::new(),
                    "no more replies".to_owned(),
                )
            })?;
            let body: LazyBody = Box::pin(async move { Ok(reply) });
            Ok(Response::builder()
                .header("content-type", "application/json")
                .body(body)?)
        }
    }

    fn send_multipart(
        &self,
        _req: Request<MultipartForm>,
    ) -> impl Future<Output = Result<Response<LazyBody>>> + Send + 'static {
        std::future::ready(Err(Error::StreamEnded))
    }

    fn send_streaming(
        &self,
        _req: Request<Bytes>,
    ) -> impl Future<Output = Result<StreamingResponse>> + Send {
        std::future::ready(Err(Error::StreamEnded))
    }
}

/// A Messages API reply that calls `tool` with `input`.
pub(crate) fn tool_use(id: &str, tool: &str, input: &impl serde::Serialize) -> String {
    reply(
        id,
        &serde_json::json!([{"type": "tool_use", "id": format!("toolu_{id}"), "name": tool, "input": input}]),
        "tool_use",
    )
}

/// A Messages API reply with `content` that stopped for `stop_reason`.
pub(crate) fn reply(id: &str, content: &impl serde::Serialize, stop_reason: &str) -> String {
    serde_json::json!({
        "id": format!("msg_{id}"),
        "type": "message",
        "role": "assistant",
        "model": "claude-opus-5-5",
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "usage": {"input_tokens": 1000, "output_tokens": 100}
    })
    .to_string()
}

/// A Messages API reply with only text.
pub(crate) fn text(id: &str, text: &str) -> String {
    reply(
        id,
        &serde_json::json!([{"type": "text", "text": text}]),
        "end_turn",
    )
}

/// A trial builder that answers with prepared attempts, in order, and keeps the Dockerfiles. With
/// no attempt left, a build never ends.
#[derive(Debug, Clone, Default)]
pub(crate) struct Script {
    attempts: Arc<Mutex<VecDeque<Attempt>>>,
    pub(crate) built: Arc<Mutex<Vec<String>>>,
}

impl Script {
    pub(crate) fn new(attempts: impl IntoIterator<Item = Attempt>) -> Self {
        Self {
            attempts: Arc::new(Mutex::new(attempts.into_iter().collect())),
            built: Arc::default(),
        }
    }
}

impl TrialBuild for Script {
    fn build(&self, dockerfile: &str, _dockerignore: &str) -> impl Future<Output = Attempt> + Send {
        self.built.lock().unwrap().push(dockerfile.to_owned());
        let next = self.attempts.lock().unwrap().pop_front();
        async move {
            match next {
                Some(attempt) => attempt,
                None => std::future::pending().await,
            }
        }
    }
}

/// A failed attempt.
pub(crate) fn failed(summary: &str) -> Attempt {
    Attempt::Failed {
        summary: summary.to_owned(),
        log: format!("#[2/2] RUN npm ci\n{summary}"),
    }
}
