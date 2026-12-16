//! Soniox 실시간 STT (WebSocket). 끊기면 스스로 다시 연결한다.
//! 문서: https://docs.soniox.com/stt/api-reference/websocket-api

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

const URL: &str = "wss://stt-rt.soniox.com/transcribe-websocket";
const MODEL: &str = "stt-rt-v6";
/// 서버 유휴 제한은 20초.
const KEEPALIVE: Duration = Duration::from_secs(5);
/// 스트림 끝을 알린 뒤 마지막 응답을 기다리는 시간.
const FINISH_WAIT: Duration = Duration::from_secs(15);

pub enum Event {
    /// `finals` 는 새로 확정된 토큰(`<end>` 는 발화 끝), `pending` 은 아직 바뀔 수 있는 뒷부분 전체.
    Tokens { finals: Vec<String>, pending: String },
    /// 연결 상태 안내. 빈 문자열이면 정상.
    Status(String),
    /// 받아쓰기가 끝났다. `Some` 이면 오류로 끝난 것.
    Done(Option<String>),
}

enum Fail {
    Retry(String),
    Fatal(String),
}

/// `audio` 로 들어오는 모노 s16le 를 받아쓴다. 보내는 쪽이 drop 되면 마무리하고 `Done` 을 낸다.
pub async fn run(key: String, sample_rate: u32, mut audio: mpsc::Receiver<Vec<u8>>, emit: impl Fn(Event)) {
    let url = std::env::var("RECOSORI_STT_URL").unwrap_or_else(|_| URL.into());
    let mut backoff = 1;
    let mut failed_after_stop = 0;
    loop {
        let started = Instant::now();
        match session(&url, &key, sample_rate, &mut audio, &emit).await {
            Ok(()) => return emit(Event::Done(None)),
            Err(Fail::Fatal(e)) => return emit(Event::Done(Some(e))),
            Err(Fail::Retry(e)) => {
                // 녹음이 이미 끝났는데도 계속 연결이 안 되면 포기한다.
                if audio.is_closed() {
                    failed_after_stop += 1;
                    if failed_after_stop >= 2 {
                        return emit(Event::Done(Some(format!("연결이 끊겨 마지막 구간을 받아쓰지 못했습니다 ({e})"))));
                    }
                }
                if started.elapsed() > Duration::from_secs(30) {
                    backoff = 1;
                }
                emit(Event::Status(format!("연결이 끊겨 다시 연결하는 중입니다… ({e})")));
                sleep(Duration::from_secs(backoff)).await;
                backoff = (backoff * 2).min(10);
            }
        }
    }
}

async fn session(
    url: &str,
    key: &str,
    sample_rate: u32,
    audio: &mut mpsc::Receiver<Vec<u8>>,
    emit: &impl Fn(Event),
) -> Result<(), Fail> {
    let mut request = url.into_client_request().map_err(|e| Fail::Fatal(e.to_string()))?;
    let auth = format!("Bearer {key}").parse().map_err(|_| Fail::Fatal("API 키 형식이 올바르지 않습니다".into()))?;
    request.headers_mut().insert(AUTHORIZATION, auth);

    let ws = match timeout(Duration::from_secs(10), tokio_tungstenite::connect_async(request)).await {
        Ok(Ok((ws, _))) => ws,
        Ok(Err(WsError::Http(r))) if matches!(r.status().as_u16(), 401..=403) => {
            return Err(Fail::Fatal(format!("Soniox 인증에 실패했습니다 ({}). API 키를 확인해 주세요.", r.status())));
        }
        Ok(Err(e)) => return Err(Fail::Retry(e.to_string())),
        Err(_) => return Err(Fail::Retry("연결 시간 초과".into())),
    };
    let (mut sink, mut stream) = ws.split();
    let config = json!({
        "model": MODEL,
        "audio_format": "pcm_s16le",
        "sample_rate": sample_rate,
        "num_channels": 1,
        "language_hints": ["ko", "en"],
        "enable_endpoint_detection": true,
    });
    sink.send(Message::text(config.to_string())).await.map_err(|e| Fail::Retry(e.to_string()))?;
    emit(Event::Status(String::new()));

    // 연결이 끊기면 pending 은 다시 오지 않는다. 화면에 보이던 글자가 사라지지 않게 확정으로 넘긴다.
    let mut pending = String::new();
    let lost = |pending: &mut String, e: String| {
        if !pending.is_empty() {
            emit(Event::Tokens { finals: vec![std::mem::take(pending)], pending: String::new() });
        }
        Fail::Retry(e)
    };

    let mut keepalive = tokio::time::interval(KEEPALIVE);
    let mut finish_by: Option<Instant> = None;
    loop {
        tokio::select! {
            chunk = audio.recv(), if finish_by.is_none() => {
                let message = match chunk {
                    Some(chunk) => Message::binary(chunk),
                    None => {
                        finish_by = Some(Instant::now() + FINISH_WAIT);
                        Message::text("")
                    }
                };
                if let Err(e) = sink.send(message).await {
                    return Err(lost(&mut pending, e.to_string()));
                }
            }
            _ = keepalive.tick(), if finish_by.is_none() => {
                if let Err(e) = sink.send(Message::text(r#"{"type":"keepalive"}"#)).await {
                    return Err(lost(&mut pending, e.to_string()));
                }
            }
            _ = sleep_until(finish_by.unwrap_or_else(Instant::now)), if finish_by.is_some() => {
                return Err(lost(&mut pending, "마무리 응답 시간 초과".into()));
            }
            msg = stream.next() => {
                let text = match msg {
                    Some(Ok(Message::Text(text))) => text,
                    Some(Ok(Message::Close(_))) | None => return Err(lost(&mut pending, "서버가 연결을 닫았습니다".into())),
                    Some(Ok(_)) => continue,
                    Some(Err(e)) => return Err(lost(&mut pending, e.to_string())),
                };
                let res: Response = match serde_json::from_str(text.as_str()) {
                    Ok(res) => res,
                    Err(_) => continue,
                };
                if let Some(code) = res.error_code {
                    let message = format!("Soniox 오류 {code}: {}", res.error_message.unwrap_or_default());
                    return Err(match code {
                        // 413 은 한 연결의 최대 길이(300분)를 채운 것. 새 연결로 이어 간다.
                        408 | 413 | 429 | 500..=599 => lost(&mut pending, message),
                        _ => Fail::Fatal(message),
                    });
                }
                let (finals, rest) = split_tokens(res.tokens);
                pending = rest;
                if !finals.is_empty() || !pending.is_empty() || res.finished {
                    emit(Event::Tokens { finals, pending: pending.clone() });
                }
                if res.finished {
                    return Ok(());
                }
            }
        }
    }
}

#[derive(Deserialize)]
struct Response {
    #[serde(default)]
    tokens: Vec<Token>,
    #[serde(default)]
    finished: bool,
    error_code: Option<u32>,
    error_message: Option<String>,
}

#[derive(Deserialize)]
struct Token {
    text: String,
    #[serde(default)]
    is_final: bool,
}

fn split_tokens(tokens: Vec<Token>) -> (Vec<String>, String) {
    let mut finals = Vec::new();
    let mut pending = String::new();
    for t in tokens {
        if t.is_final {
            finals.push(t.text);
        } else {
            pending.push_str(&t.text);
        }
    }
    (finals, pending)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_final_and_pending() {
        let res: Response = serde_json::from_str(
            r#"{"tokens":[{"text":"안녕","is_final":true,"confidence":0.9},{"text":"<end>","is_final":true},
                          {"text":" hel","is_final":false},{"text":"lo","is_final":false}],
                "final_audio_proc_ms":760,"total_audio_proc_ms":900}"#,
        )
        .unwrap();
        let (finals, pending) = split_tokens(res.tokens);
        assert_eq!(finals, ["안녕", "<end>"]);
        assert_eq!(pending, " hello");
        assert!(!res.finished);
    }

    #[test]
    fn parses_error_and_finished() {
        let e: Response =
            serde_json::from_str(r#"{"tokens":[],"error_code":401,"error_type":"unauthenticated","error_message":"x"}"#).unwrap();
        assert_eq!(e.error_code, Some(401));
        let f: Response = serde_json::from_str(r#"{"tokens":[],"finished":true}"#).unwrap();
        assert!(f.finished);
    }
}
