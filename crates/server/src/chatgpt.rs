//! Single-owner ChatGPT plan gateway. The browser never receives OAuth credentials.
use crate::{
    AppState,
    ai::{self, AiError},
    fs::FsRoot,
};
use axum::{
    Json, Router,
    body::Body,
    extract::{Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::post,
};
use serde_json::{Value, json};
use shared::ai::ChatRequest;
use siwc::{AccountState, AppName, Client, Https, plan::ResponseRequest, store::PrivateFiles};
use std::{
    net::SocketAddr,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{Semaphore, mpsc},
    task::spawn_blocking,
};

struct Plan {
    client: Client,
    // Serialize interactive changes and inference, including refresh token rotation.
    gate: Arc<Semaphore>,
    login: Mutex<Login>,
}
#[derive(Default)]
struct Login {
    pending: bool,
    error: Option<String>,
}

pub fn router(
    addr: SocketAddr,
    fs: Option<&FsRoot>,
    apps: &Path,
    dist: &Path,
) -> Result<Router<Arc<AppState>>, Box<dyn std::error::Error>> {
    let Some(dir) = std::env::var_os("WEB_DESKTOP_CHATGPT_DIR") else {
        return Ok(Router::new());
    };
    if !addr.ip().is_loopback() {
        return Err(
            "ChatGPT requires a loopback listener. Use SSH forwarding for a personal VM.".into(),
        );
    }
    let dir = Path::new(&dir);
    if !dir.is_absolute() {
        return Err("WEB_DESKTOP_CHATGPT_DIR must be absolute".into());
    }
    let dir = dir.canonicalize()?;
    for root in [fs.map(FsRoot::root), Some(apps), Some(dist)]
        .into_iter()
        .flatten()
    {
        if root.try_exists()? && dir.starts_with(root.canonicalize()?) {
            return Err("Keep ChatGPT credentials outside all served folders".into());
        }
    }
    let client = Client::builder(
        AppName::new("Web Desktop")?,
        PrivateFiles::open(dir)?,
        Https::new()?,
    )
    .callback_port(53124)
    .build();
    let plan = Arc::new(Plan {
        client,
        gate: Arc::new(Semaphore::new(1)),
        login: Mutex::default(),
    });
    Ok(Router::new()
        .route("/api/chatgpt/status", post(status))
        .route("/api/chatgpt/login", post(login))
        .route("/api/chatgpt/logout", post(logout))
        .route("/api/chatgpt/chat", post(chat))
        .route_layer(middleware::from_fn(local_origin))
        .with_state(plan))
}

// Even an HTML form POST must come from this same loopback origin.
async fn local_origin(req: Request, next: Next) -> Response {
    let h = req.headers();
    let host = h.get("host").and_then(|v| v.to_str().ok()).unwrap_or("");
    let origin = h.get("origin").and_then(|v| v.to_str().ok());
    let local = host
        .parse::<axum::http::uri::Authority>()
        .is_ok_and(|a| matches!(a.host(), "localhost" | "127.0.0.1" | "[::1]"));
    if !local || origin != Some(format!("http://{host}").as_str()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    next.run(req).await
}
fn failure(e: siwc::Error) -> AiError {
    AiError::Upstream(format!(
        "ChatGPT: {:?}. Check your plan or sign in again.",
        e.kind()
    ))
}
fn worker(_: tokio::task::JoinError) -> AiError {
    AiError::Internal("ChatGPT worker stopped".into())
}
impl Plan {
    fn reserve(&self) -> Result<tokio::sync::OwnedSemaphorePermit, AiError> {
        self.gate
            .clone()
            .try_acquire_owned()
            .map_err(|_| AiError::RateLimited("ChatGPT is busy. Try again shortly.".into()))
    }
}
async fn login(State(p): State<Arc<Plan>>) -> Result<Redirect, AiError> {
    let permit = p.reserve()?;
    spawn_blocking(move || {
        let c = &p.client;
        let flow = match c.selected_account().map_err(failure)? {
            Some(a) if a.state() == AccountState::RegistrationRejected => {
                drop(c.forget(a.id()).map_err(failure)?);
                c.add_account()
            }
            Some(a) if a.state() == AccountState::SignedIn && !a.plan_use() => {
                c.enable_plan_use(a.id())
            }
            Some(a) => c.sign_in_again(a.id()),
            None if c.unfinished_registration().map_err(failure)?.is_some() => {
                c.resume_unfinished_registration()
            }
            None => c.add_account(),
        }
        .map_err(failure)?;
        let redirect = Redirect::to(flow.start_link());
        *p.login.lock().unwrap() = Login {
            pending: true,
            error: None,
        };
        spawn_blocking(move || {
            let result = flow
                .finish(Duration::from_secs(300))
                .and_then(|done| p.client.select_account(Some(done.account().id())));
            drop(permit);
            *p.login.lock().unwrap() = Login {
                pending: false,
                error: result
                    .err()
                    .map(|e| format!("ChatGPT sign-in failed: {:?}", e.kind())),
            };
        });
        Ok(redirect)
    })
    .await
    .map_err(worker)?
}

async fn logout(State(p): State<Arc<Plan>>) -> Result<StatusCode, AiError> {
    let permit = p.reserve()?;
    spawn_blocking(move || {
        let _permit = permit;
        if let Some(a) = p.client.selected_account().map_err(failure)? {
            let out = p.client.sign_out(a.id()).map_err(failure)?;
            if !out.revocation_confirmed() {
                p.login.lock().unwrap().error = Some("Signed out locally. Remove Web Desktop in ChatGPT settings to confirm revocation.".into());
                return Ok(StatusCode::NO_CONTENT);
            }
        }
        *p.login.lock().unwrap() = Login::default();
        Ok(StatusCode::NO_CONTENT)
    })
    .await
    .map_err(worker)?
}

async fn status(State(p): State<Arc<Plan>>) -> Result<Json<Value>, AiError> {
    spawn_blocking(move || {
        let mut value = json!({"models":[],"pending":false});
        {
            let login = p.login.lock().unwrap();
            if login.pending {
                return Ok(Json(json!({"pending":true,"models":[]})));
            }
            value["error"] = json!(login.error);
        }
        if let Some(a) = p
            .client
            .selected_account()
            .map_err(failure)?
            .filter(|a| a.state() == AccountState::SignedIn)
        {
            value["account"] = json!(
                a.identity()
                    .email()
                    .or(a.identity().name())
                    .unwrap_or("ChatGPT")
            );
            if a.plan_use() {
                let _permit = p.reserve()?;
                match p.client.models(a.id()) {
                    Ok(list) => {
                        value["models"] = json!(list.iter().map(|m| m.id()).collect::<Vec<_>>())
                    }
                    Err(e) => {
                        value["error"] =
                            json!(format!("Could not list ChatGPT models: {:?}", e.kind()))
                    }
                }
            } else {
                value["error"] = json!("Continue with ChatGPT to allow plan usage.")
            }
        }
        Ok(Json(value))
    })
    .await
    .map_err(worker)?
}

fn request_body(r: &ChatRequest) -> Result<ResponseRequest, AiError> {
    ai::validate(r)?;
    if !r.stream || r.model.as_deref().unwrap_or("").is_empty() {
        return Err(AiError::BadRequest(
            "Choose a ChatGPT model and enable streaming".into(),
        ));
    }
    ResponseRequest::from_json(
        &json!({"model":r.model,"input":r.messages,"stream":true,"store":false}).to_string(),
    )
    .map_err(failure)
}
fn frame(text: &str) -> String {
    format!(
        "data: {}\n\n",
        json!({"choices":[{"delta":{"content":text}}]})
    )
}
// Own cancellation from before the first byte through the last SSE frame.
struct CancelOnDrop(siwc::Canceller);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

async fn chat(State(p): State<Arc<Plan>>, Json(r): Json<ChatRequest>) -> Result<Response, AiError> {
    let request = request_body(&r)?;
    let permit = p.reserve()?;
    let (tx, rx) = mpsc::channel::<String>(16);
    let cancel = siwc::Canceller::new();
    let guard = CancelOnDrop(cancel.clone());
    let (ready, started) = tokio::sync::oneshot::channel();
    spawn_blocking(move || {
        let _permit = permit;
        let open = || {
            let a = p
                .client
                .selected_account()
                .map_err(failure)?
                .ok_or_else(|| AiError::Denied("Sign in with ChatGPT first".into()))?;
            a.check_plan_use().map_err(failure)?;
            p.client
                .stream_response_cancellable(a.id(), &request, &cancel)
                .map_err(failure)
        };
        let events = match open() {
            Ok(s) => s,
            Err(e) => {
                let _ = ready.send(Err(e));
                return;
            }
        };
        if ready.send(Ok(())).is_err() {
            return;
        }
        for event in events {
            if tx.is_closed() {
                return;
            }
            match event {
                Ok(e) => {
                    if let Some(text) = e.text_delta() {
                        if tx.blocking_send(frame(text)).is_err() {
                            return;
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.blocking_send(format!(
                        "data: {}\n\n",
                        json!({"error":format!("ChatGPT stream failed: {:?}",e.kind())})
                    ));
                    return;
                }
            }
        }
        let _ = tx.blocking_send("data: [DONE]\n\n".into());
    });
    started
        .await
        .map_err(|_| AiError::Internal("ChatGPT failed to start".into()))??;
    let body = futures_util::stream::unfold((rx, guard), |(mut rx, guard)| async move {
        rx.recv()
            .await
            .map(|s| (Ok::<_, std::convert::Infallible>(s), (rx, guard)))
    });
    Ok((
        [
            ("content-type", "text/event-stream"),
            ("cache-control", "no-store"),
        ],
        Body::from_stream(body),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::ai::ChatMessage;
    use siwc::{
        store::MemoryStore,
        testing::{FakeProvider, FakeResponse, FakeUser},
    };

    fn session(user: FakeUser) -> (Arc<Plan>, FakeProvider) {
        let provider = FakeProvider::new();
        provider.set_models(&[("test-model", "Test")]);
        let client = Client::new(
            AppName::new("Web Desktop").unwrap(),
            MemoryStore::new(),
            provider.transport(),
        );
        let flow = client.add_account().unwrap();
        provider.approve(&flow, user);
        let a = flow.finish(Duration::from_secs(5)).unwrap().into_account();
        client.select_account(Some(a.id())).unwrap();
        (
            Arc::new(Plan {
                client,
                gate: Arc::new(Semaphore::new(1)),
                login: Mutex::default(),
            }),
            provider,
        )
    }

    fn request() -> Json<ChatRequest> {
        Json(ChatRequest {
            model: Some("test-model".into()),
            stream: true,
            messages: vec![
                ChatMessage::user("hi"),
                ChatMessage::assistant("hello"),
                ChatMessage::user("again"),
            ],
        })
    }
    async fn read(response: Response) -> String {
        String::from_utf8(
            axum::body::to_bytes(response.into_body(), 65536)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap()
    }
    #[tokio::test]
    async fn plan_stream_preserves_history_and_logout_blocks_requests() {
        let (p, provider) = session(FakeUser::new("me@example.invalid"));
        let Json(info) = status(State(p.clone())).await.unwrap();
        assert_eq!(info["models"][0], "test-model");
        provider.push_response(FakeResponse::text(&["a", "b"]));
        let output = read(chat(State(p.clone()), request()).await.unwrap()).await;
        assert_eq!(
            output,
            format!("{}{}data: [DONE]\n\n", frame("a"), frame("b"))
        );
        let body: Value = serde_json::from_str(provider.plan_requests().last().unwrap()).unwrap();
        assert_eq!(body["input"][1]["role"], "assistant");
        assert_eq!(body["store"], false);
        assert_eq!(body["stream"], true);
        logout(State(p.clone())).await.unwrap();
        assert!(chat(State(p), request()).await.is_err());
    }
    #[tokio::test]
    async fn identity_alone_does_not_grant_plan_access() {
        let (p, provider) = session(FakeUser::new("me@example.invalid").without_plan_use());
        assert!(chat(State(p), request()).await.is_err());
        assert!(provider.plan_requests().is_empty());
    }
    #[tokio::test]
    async fn incomplete_answers_are_not_marked_complete() {
        let (p, provider) = session(FakeUser::new("me@example.invalid"));
        provider.push_response(
            FakeResponse::stream()
                .created()
                .delta("partial")
                .incomplete("max_output_tokens"),
        );
        let output = read(chat(State(p), request()).await.unwrap()).await;
        assert!(
            output.contains("partial") && output.contains("error") && !output.contains("[DONE]")
        );
    }
}
