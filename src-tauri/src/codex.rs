use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use tauri::{AppHandle, Emitter};
#[cfg(unix)]
use tokio::net::UnixStream;
#[cfg(windows)]
mod windows_socket;
#[cfg(windows)]
use windows_socket::UnixStream;
use tokio::sync::{Mutex, oneshot};
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message as WsMessage;

// ── CodexEvent（發送到前端）──────────────────────────

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event_type")]
pub enum CodexEvent {
    Connected,
    ThreadReady {
        thread_id: String,
    },
    TextDelta {
        delta: String,
    },
    TextComplete {
        text: String,
    },
    ItemStarted {
        item_type: String,
        item_id: String,
        details: Value,
    },
    ItemCompleted {
        item_type: String,
        item_id: String,
        text: Option<String>,
        details: Value,
    },
    TurnComplete {
        turn_id: String,
    },
    Error {
        message: String,
    },
    ProcessExited,
}

// ── WebSocket writer type ───────────────────────────

type Socket = tokio_tungstenite::WebSocketStream<UnixStream>;
type WsWriter = futures_util::stream::SplitSink<Socket, WsMessage>;

#[derive(Default)]
pub struct CodexProcess {
    ws_writer: Option<WsWriter>,
    reader: Option<tokio::task::JoinHandle<()>>,
    next_request_id: u64,
    pending_requests: HashMap<u64, oneshot::Sender<Result<Value, String>>>,
    pub current_thread_id: Option<String>,
}

// ── JSON-RPC 送出（透過 WebSocket）─────────────────

async fn send_request(
    process: &Arc<Mutex<CodexProcess>>,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    let (tx, rx) = oneshot::channel();
    let request_id;

    {
        let mut proc = process.lock().await;
        proc.next_request_id += 1;
        request_id = proc.next_request_id;

        let msg = json!({
            "id": request_id,
            "method": method,
            "params": params,
        });

        let writer = proc.ws_writer.as_mut()
            .ok_or("WebSocket 尚未連線")?;
        let text = serde_json::to_string(&msg).map_err(|e| e.to_string())?;
        writer.send(WsMessage::Text(text.into()))
            .await
            .map_err(|e| format!("WebSocket 送出失敗: {}", e))?;
        proc.pending_requests.insert(request_id, tx);
    }

    eprintln!("[Codex] → request id={} method={}", request_id, method);

    rx.await.map_err(|_| "request channel 已關閉".to_string())?
}

fn apply_model(params: &mut Value, model: Option<&str>) {
    let Some(model) = model.map(str::trim).filter(|m| !m.is_empty()) else {
        return;
    };

    if let Some(obj) = params.as_object_mut() {
        obj.insert("model".to_string(), json!(model));
    }
}

// ── WebSocket reader 背景任務 ───────────────────────

fn spawn_ws_reader(
    mut reader: futures_util::stream::SplitStream<Socket>,
    process: Arc<Mutex<CodexProcess>>,
    app: AppHandle,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(msg_result) = reader.next().await {
            match msg_result {
                Ok(WsMessage::Text(text)) => {
                    let text_str: &str = &text;
                    if text_str.trim().is_empty() {
                        continue;
                    }
                    handle_message(text_str, &process, &app).await;
                }
                Ok(WsMessage::Close(_)) => {
                    eprintln!("[Codex] WebSocket 已關閉");
                    break;
                }
                Ok(_) => {} // Ping/Pong/Binary — ignore
                Err(e) => {
                    eprintln!("[Codex] WebSocket 錯誤: {}", e);
                    break;
                }
            }
        }
        let mut proc = process.lock().await;
        proc.ws_writer = None;
        proc.current_thread_id = None;
        proc.pending_requests.clear();
        let _ = app.emit("codex-event", CodexEvent::ProcessExited);
    })
}

// ── 訊息路由 ────────────────────────────────────────

async fn handle_message(
    text: &str,
    process: &Arc<Mutex<CodexProcess>>,
    app: &AppHandle,
) {
    let json: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[Codex] 非 JSON 資料: {} ({})", &text[..text.len().min(200)], e);
            return;
        }
    };

    // 有 id 的是 response，比對 pending_requests
    if let Some(id) = json.get("id").and_then(|v| v.as_u64()) {
        let mut proc = process.lock().await;
        if let Some(tx) = proc.pending_requests.remove(&id) {
            if let Some(error) = json.get("error") {
                let msg = error.get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("unknown error")
                    .to_string();
                eprintln!("[Codex] ← error response id={}: {}", id, msg);
                let _ = tx.send(Err(msg));
            } else {
                let result = json.get("result").cloned().unwrap_or(Value::Null);
                eprintln!("[Codex] ← response id={}", id);
                let _ = tx.send(Ok(result));
            }
        }
        return;
    }

    // 無 id 的是 notification
    let method = match json.get("method").and_then(|m| m.as_str()) {
        Some(m) => m,
        None => return,
    };
    let params = json.get("params").cloned().unwrap_or(Value::Null);

    match method {
        "thread/started" => {
            if let Some(thread_id) = params.get("thread")
                .and_then(|t| t.get("id"))
                .and_then(|id| id.as_str())
            {
                eprintln!("[Codex] thread/started: {}", thread_id);
                let _ = app.emit("codex-event", CodexEvent::ThreadReady {
                    thread_id: thread_id.to_string(),
                });
            }
        }
        "item/agentMessage/delta" => {
            if let Some(delta) = params.get("delta").and_then(|d| d.as_str()) {
                let _ = app.emit("codex-event", CodexEvent::TextDelta {
                    delta: delta.to_string(),
                });
            }
        }
        "item/started" => {
            let item_type = params.get("item")
                .and_then(|i| i.get("type"))
                .and_then(|t| t.as_str())
                .unwrap_or("unknown")
                .to_string();
            let item_id = params.get("item")
                .and_then(|i| i.get("id"))
                .and_then(|id| id.as_str())
                .unwrap_or("")
                .to_string();

            if item_type != "agentMessage" {
                eprintln!("[Codex] item/started: type={} id={}", item_type, item_id);
                let _ = app.emit("codex-event", CodexEvent::ItemStarted {
                    item_type,
                    item_id,
                    details: params.get("item").cloned().unwrap_or(Value::Null),
                });
            }
        }
        "item/completed" => {
            let item_type = params.get("item")
                .and_then(|i| i.get("type"))
                .and_then(|t| t.as_str())
                .unwrap_or("unknown")
                .to_string();
            let item_id = params.get("item")
                .and_then(|i| i.get("id"))
                .and_then(|id| id.as_str())
                .unwrap_or("")
                .to_string();
            let text = params.get("item")
                .and_then(|i| i.get("text"))
                .and_then(|t| t.as_str())
                .map(|s| s.to_string());

            if item_type == "agentMessage" {
                let _ = app.emit("codex-event", CodexEvent::TextComplete {
                    text: text.unwrap_or_default(),
                });
            } else {
                eprintln!("[Codex] item/completed: type={} id={}", item_type, item_id);
                let _ = app.emit("codex-event", CodexEvent::ItemCompleted {
                    item_type,
                    item_id,
                    text,
                    details: params.get("item").cloned().unwrap_or(Value::Null),
                });
            }
        }
        "turn/completed" => {
            let turn_id = params.get("turn")
                .and_then(|t| t.get("id"))
                .and_then(|id| id.as_str())
                .unwrap_or("")
                .to_string();
            eprintln!("[Codex] turn/completed: {}", turn_id);
            let _ = app.emit("codex-event", CodexEvent::TurnComplete { turn_id });
        }
        "error" => {
            let msg = serde_json::to_string(&params).unwrap_or_default();
            eprintln!("[Codex] error notification: {}", msg);
            let _ = app.emit("codex-event", CodexEvent::Error { message: msg });
        }
        "mcpServer/startupStatus/updated" => {
            let name = params.get("name").and_then(|n| n.as_str()).unwrap_or("?");
            let status = params.get("status").and_then(|s| s.as_str()).unwrap_or("?");
            eprintln!("[Codex] MCP server {}: {}", name, status);
        }
        _ => {
            eprintln!("[Codex] unhandled notification: {}", method);
        }
    }
}

// ── 公開 API ────────────────────────────────────────

async fn connect_socket() -> Result<Socket, String> {
    let home = dirs::home_dir().ok_or("找不到使用者家目錄")?;
    let path = home.join(".codex/app-server-control/app-server-control.sock");
    let stream = UnixStream::connect(&path).await.map_err(|e| format!(
        "無法連線到 Codex 常駐程式（{}）：{}。請執行 codex app-server daemon version 確認狀態；若尚未啟動，請執行 codex app-server daemon start，再按一次連線。",
        path.display(), e
    ))?;
    // The URI supplies the HTTP Host and path. The transport is the connected socket.
    let (mut ws, _) = tokio_tungstenite::client_async("ws://localhost/", stream)
        .await.map_err(|e| format!("WebSocket 握手失敗：{e}"))?;
    let init = json!({"id": 0, "method": "initialize", "params": {
        "clientInfo": {"name": "xiaokui_alive", "version": env!("CARGO_PKG_VERSION")}
    }});
    ws.send(WsMessage::text(init.to_string())).await.map_err(|e| e.to_string())?;
    loop {
        let msg = ws.next().await.ok_or("Codex 在初始化時中斷連線")?
            .map_err(|e| e.to_string())?;
        if let WsMessage::Text(text) = msg {
            let response: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
            if response["id"].as_u64() == Some(0) {
                if !response["result"].is_object() {
                    return Err(format!("Codex 初始化失敗：{}", response["error"]));
                }
                break;
            }
        }
    }
    ws.send(WsMessage::text(json!({"method":"initialized","params":{}}).to_string()))
        .await.map_err(|e| e.to_string())?;
    Ok(ws)
}

pub async fn start(app: AppHandle, process: Arc<Mutex<CodexProcess>>) -> Result<(), String> {
    let mut proc = process.lock().await;
    let ws = tokio::time::timeout(std::time::Duration::from_secs(10), connect_socket())
        .await.map_err(|_| "Codex 常駐程式連線逾時，請確認狀態後重試")??;
    proc.disconnect();
    let (writer, reader) = ws.split();
    proc.ws_writer = Some(writer);
    proc.reader = Some(spawn_ws_reader(reader, process.clone(), app.clone()));
    let _ = app.emit("codex-event", CodexEvent::Connected);
    Ok(())
}

impl CodexProcess {
    fn disconnect(&mut self) {
        if let Some(reader) = self.reader.take() {
            reader.abort();
        }
        self.ws_writer = None;
        self.pending_requests.clear();
        self.current_thread_id = None;
    }
}

pub async fn stop(process: Arc<Mutex<CodexProcess>>) -> Result<(), String> {
    process.lock().await.disconnect();
    Ok(())
}

/// 建立新 thread
pub async fn create_thread(
    process: &Arc<Mutex<CodexProcess>>,
    cwd: &str,
    model: Option<&str>,
) -> Result<String, String> {
    let mut params = json!({
        "cwd": cwd,
        "approvalPolicy": "never",
        "sandbox": "danger-full-access",
    });
    apply_model(&mut params, model);

    let result = send_request(process, "thread/start", params).await?;

    let thread_id = result.get("thread")
        .and_then(|t| t.get("id"))
        .and_then(|id| id.as_str())
        .ok_or("thread/start 回應中沒有 thread.id")?
        .to_string();

    {
        let mut proc = process.lock().await;
        proc.current_thread_id = Some(thread_id.clone());
    }

    eprintln!("[Codex] ✅ thread 已建立: {}", thread_id);
    Ok(thread_id)
}

/// 恢復已有 thread
pub async fn resume_thread(
    process: &Arc<Mutex<CodexProcess>>,
    thread_id: &str,
    cwd: &str,
    model: Option<&str>,
) -> Result<(), String> {
    let mut params = json!({
        "threadId": thread_id,
        "cwd": cwd,
        "approvalPolicy": "never",
        "sandbox": "danger-full-access",
    });
    apply_model(&mut params, model);

    send_request(process, "thread/resume", params).await?;

    {
        let mut proc = process.lock().await;
        proc.current_thread_id = Some(thread_id.to_string());
    }

    eprintln!("[Codex] ✅ thread 已恢復: {}", thread_id);
    Ok(())
}

/// 送出 prompt（開始新 turn）
pub async fn send_prompt(
    process: &Arc<Mutex<CodexProcess>>,
    thread_id: &str,
    text: &str,
    image_paths: &[String],
    cwd: &str,
    model: Option<&str>,
) -> Result<String, String> {
    let mut input = Vec::new();
    if !text.trim().is_empty() {
        input.push(json!({
            "type": "text",
            "text": text,
        }));
    }
    for path in image_paths {
        input.push(json!({
            "type": "localImage",
            "path": path,
        }));
    }
    if input.is_empty() {
        return Err("turn/start 至少要有文字或圖片輸入".to_string());
    }

    let mut params = json!({
        "threadId": thread_id,
        "input": input,
        "cwd": cwd,
        "approvalPolicy": "never",
        "sandboxPolicy": {
            "type": "dangerFullAccess"
        }
    });
    apply_model(&mut params, model);

    let result = send_request(process, "turn/start", params).await?;

    let turn_id = result.get("turn")
        .and_then(|t| t.get("id"))
        .and_then(|id| id.as_str())
        .unwrap_or("")
        .to_string();

    eprintln!("[Codex] ✅ turn 已開始: {}", turn_id);
    Ok(turn_id)
}

/// 列出可用 threads
pub async fn list_threads(
    process: &Arc<Mutex<CodexProcess>>,
) -> Result<Value, String> {
    send_request(process, "thread/list", json!({})).await
}
