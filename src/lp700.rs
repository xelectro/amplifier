use futures_util::StreamExt;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::RwLock,
    time::{sleep, timeout},
};
use tokio_tungstenite::connect_async;

const METER_WS: &str = "ws://100.93.227.62:8089/ws";

// One upstream connection supplies every Amplifier SSE client. The latest
// telemetry is cached so a newly opened meter window receives it promptly.
pub async fn run(latest: Arc<RwLock<Option<Value>>>) {
    let mut retry_seconds = 1;
    loop {
        match connect_async(METER_WS).await {
            Ok((mut socket, _)) => {
                retry_seconds = 1;
                loop {
                    match timeout(Duration::from_secs(10), socket.next()).await {
                        Ok(Some(Ok(message))) if message.is_text() => {
                            if let Ok(frame) =
                                serde_json::from_str::<Value>(message.to_text().unwrap_or(""))
                            {
                                if frame.get("type").and_then(Value::as_str) == Some("heartbeat")
                                    && frame.get("meter_connected").and_then(Value::as_bool)
                                        == Some(false)
                                {
                                    *latest.write().await = None;
                                }
                                if let Some(kind @ ("telemetry" | "scope" | "spectrum")) =
                                    frame.get("type").and_then(Value::as_str)
                                {
                                    if frame.get("data").is_some() {
                                        let mut current = latest.write().await;
                                        let state = current.get_or_insert_with(|| json!({}));
                                        if let Some(fields) = state.as_object_mut() {
                                            if kind == "telemetry" {
                                                let mode = frame
                                                    .pointer("/data/top_mode")
                                                    .and_then(Value::as_str);
                                                if mode != Some("waveform") {
                                                    fields.remove("scope");
                                                }
                                                if mode != Some("spectrum") {
                                                    fields.remove("spectrum");
                                                }
                                            }
                                            fields.insert(kind.to_owned(), frame);
                                        }
                                    }
                                }
                            }
                        }
                        Ok(Some(Ok(_))) => {}
                        _ => break,
                    }
                }
            }
            Err(error) => eprintln!("LP-700 connection failed: {error}"),
        }
        *latest.write().await = None;
        sleep(Duration::from_secs(retry_seconds)).await;
        retry_seconds = (retry_seconds * 2).min(30);
    }
}

use axum::{Json, http::StatusCode};
use futures_util::SinkExt;
use serde::Deserialize;
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite::Message};

#[derive(Deserialize)]
pub struct ControlCommand {
    action: String,
    value: Option<i32>,
}

type MeterSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;
static SELECT_LOCK: Mutex<()> = Mutex::const_new(());

fn selected_value(frame: &Value, action: &str) -> Option<i32> {
    if frame.get("type")?.as_str()? != "telemetry" {
        return None;
    }
    let data = frame.get("data")?;
    if action == "channel_set" {
        if data.get("auto_channel")?.as_bool()? {
            Some(0)
        } else {
            data.get("channel")?.as_i64().map(|n| n as i32)
        }
    } else {
        match data.get("peak_mode")?.as_str()? {
            "peak_hold" => Some(0),
            "average" => Some(1),
            "tune" => Some(2),
            _ => None,
        }
    }
}

async fn wait_for_selection(
    socket: &mut MeterSocket,
    action: &str,
    previous: Option<i32>,
) -> Result<i32, String> {
    timeout(Duration::from_secs(3), async {
        while let Some(message) = socket.next().await {
            let frame = message.map_err(|e| e.to_string())?;
            let Ok(value) = serde_json::from_str::<Value>(frame.to_text().unwrap_or("")) else {
                continue;
            };
            if value.get("type").and_then(Value::as_str) == Some("ack")
                && value.get("ok").and_then(Value::as_bool) == Some(false)
            {
                return Err(value
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("meter rejected command")
                    .to_owned());
            }
            if let Some(current) = selected_value(&value, action) {
                if previous != Some(current) {
                    return Ok(current);
                }
            }
        }
        Err("meter connection closed".to_owned())
    })
    .await
    .map_err(|_| "meter did not report the selection".to_owned())?
}

async fn set_selection(action: &str, target: i32) -> Result<(), String> {
    let valid = if action == "channel_set" {
        (0..=4).contains(&target)
    } else {
        (0..=2).contains(&target)
    };
    if !valid {
        return Err("invalid selection".to_owned());
    }
    let _guard = SELECT_LOCK.lock().await;
    let (mut socket, _) = timeout(Duration::from_secs(3), connect_async(METER_WS))
        .await
        .map_err(|_| "LP-700 connection timed out".to_owned())?
        .map_err(|e| e.to_string())?;
    let mut current = wait_for_selection(&mut socket, action, None).await?;
    let max_steps = if action == "channel_set" { 5 } else { 3 };
    for _ in 0..max_steps {
        if current == target {
            return Ok(());
        }
        let verb = if action == "channel_set" {
            "channel_step"
        } else {
            "peak_toggle"
        };
        let message = json!({"type": "command", "id": "amplifier-select", "action": verb});
        socket
            .send(Message::Text(message.to_string().into()))
            .await
            .map_err(|e| e.to_string())?;
        current = wait_for_selection(&mut socket, action, Some(current)).await?;
    }
    if current == target {
        Ok(())
    } else {
        Err("meter did not reach requested selection".to_owned())
    }
}

pub async fn command(Json(req): Json<ControlCommand>) -> (StatusCode, Json<Value>) {
    if req.action == "channel_set" || req.action == "peak_set" {
        let Some(target) = req.value else {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "reason": "missing selection"})),
            );
        };
        return match set_selection(&req.action, target).await {
            Ok(()) => (StatusCode::OK, Json(json!({"ok": true}))),
            Err(reason) => (
                StatusCode::BAD_GATEWAY,
                Json(json!({"ok": false, "reason": reason})),
            ),
        };
    }
    const ACTIONS: &[&str] = &[
        "channel_step",
        "range_step",
        "alarm_toggle",
        "peak_toggle",
        "mode_step",
    ];
    if !ACTIONS.contains(&req.action.as_str()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "reason": "unknown action"})),
        );
    }
    let Ok(Ok((mut socket, _))) = timeout(Duration::from_secs(3), connect_async(METER_WS)).await
    else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ok": false, "reason": "LP-700 unavailable"})),
        );
    };
    let mut message = json!({"type": "command", "id": "amplifier", "action": req.action});
    if let Some(value) = req.value {
        message["value"] = json!(value);
    }
    if socket
        .send(Message::Text(message.to_string().into()))
        .await
        .is_err()
    {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({"ok": false, "reason": "could not send command"})),
        );
    }
    let reply = timeout(Duration::from_secs(3), async {
        while let Some(Ok(frame)) = socket.next().await {
            if let Ok(ack) = serde_json::from_str::<Value>(frame.to_text().unwrap_or("")) {
                if ack.get("type").and_then(Value::as_str) == Some("ack") {
                    return Some(ack);
                }
            }
        }
        None
    })
    .await
    .ok()
    .flatten();
    match reply {
        Some(ack) if ack.get("ok").and_then(Value::as_bool) == Some(true) => {
            (StatusCode::OK, Json(ack))
        }
        Some(ack) => (StatusCode::CONFLICT, Json(ack)),
        None => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"ok": false, "reason": "LP-700 did not acknowledge command"})),
        ),
    }
}

async fn get_meter_json(path: &str) -> (StatusCode, Json<Value>) {
    let url = format!("http://100.93.227.62:8089/api/{path}");
    match timeout(Duration::from_secs(3), reqwest::get(url)).await {
        Ok(Ok(response)) => {
            let status = response.status();
            match response.json::<Value>().await {
                Ok(body) => (status, Json(body)),
                Err(_) => (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({"error": "invalid LP-700 response"})),
                ),
            }
        }
        _ => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "LP-700 unavailable"})),
        ),
    }
}

pub async fn config() -> (StatusCode, Json<Value>) {
    get_meter_json("config").await
}
pub async fn update() -> (StatusCode, Json<Value>) {
    get_meter_json("update").await
}
pub async fn log_level() -> (StatusCode, Json<Value>) {
    get_meter_json("log-level").await
}

pub async fn set_log_level(Json(body): Json<Value>) -> (StatusCode, Json<Value>) {
    let url = "http://100.93.227.62:8089/api/log-level";
    match timeout(
        Duration::from_secs(3),
        reqwest::Client::new().post(url).json(&body).send(),
    )
    .await
    {
        Ok(Ok(response)) => {
            let status = response.status();
            match response.json::<Value>().await {
                Ok(body) => (status, Json(body)),
                Err(_) => (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({"error": "invalid LP-700 response"})),
                ),
            }
        }
        _ => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "LP-700 unavailable"})),
        ),
    }
}
