//! 개발용 가짜 Soniox 서버. 실제 말소리 없이 긴 녹음을 빠르게 흉내 낸다.
//!
//!   cargo run --example mock_soniox -- <문단 수> <초당 문단 수> [첫 연결을 끊을 문단 번호] [402 오류를 낼 문단 번호]
//!   RECOSORI_STT_URL=ws://127.0.0.1:9123 RECOSORI_FAKE_MIC=1 SONIOX_API_KEY=x cargo run --release
//!
//! 문단을 다 보낸 뒤에는 조용히 기다리다가, 앱이 스트림 끝(빈 텍스트 프레임)을 보내면 finished 로 답한다.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

const SENTENCES: [&str; 4] = [
    "오늘 회의에서는 다음 분기 release 일정과 QA checklist 를 다시 확인했습니다.",
    " API latency 가 지난주보다 20% 줄었고, dashboard 에서도 같은 추세가 보입니다.",
    " 다음 sprint 에서는 onboarding flow 를 다듬고 고객 피드백을 반영하기로 했습니다.",
    " 담당자는 금요일까지 design review 를 마치고 결과를 공유해 주세요.",
];

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1).map(|a| a.parse::<usize>().expect("숫자 인자"));
    let total = args.next().unwrap_or(2000);
    let per_sec = args.next().unwrap_or(50);
    let drop_at = args.next();
    let fail_at = args.next();

    let listener = TcpListener::bind("127.0.0.1:9123").await.expect("bind 127.0.0.1:9123");
    let sent = Arc::new(AtomicUsize::new(0));
    let mut connection = 0;
    loop {
        let (tcp, _) = listener.accept().await.expect("accept");
        connection += 1;
        let drop_at = drop_at.filter(|_| connection == 1);
        let sent = sent.clone();
        tokio::spawn(async move {
            let mut ws = tokio_tungstenite::accept_async(tcp).await.expect("handshake");
            let config = ws.next().await;
            eprintln!("연결 {connection}: {config:?}");
            let mut pace = tokio::time::interval(Duration::from_micros(1_000_000 / per_sec as u64));
            let mut audio_bytes = 0usize;
            loop {
                tokio::select! {
                    msg = ws.next() => match msg {
                        Some(Ok(Message::Binary(b))) => audio_bytes += b.len(),
                        Some(Ok(Message::Text(t))) if t.is_empty() => {
                            let _ = ws.send(Message::text(json!({"tokens": [], "finished": true}).to_string())).await;
                            eprintln!("연결 {connection}: 끝. 받은 오디오 {audio_bytes} 바이트, 보낸 문단 {}", sent.load(Ordering::Relaxed));
                            return;
                        }
                        Some(Ok(_)) => {}
                        _ => return eprintln!("연결 {connection}: 클라이언트가 끊음"),
                    },
                    _ = pace.tick(), if sent.load(Ordering::Relaxed) < total => {
                        let n = sent.fetch_add(1, Ordering::Relaxed);
                        if Some(n) == fail_at {
                            eprintln!("연결 {connection}: 문단 {n} 에서 402 오류");
                            let error = json!({"tokens": [], "error_code": 402, "error_type": "organization_balance_exhausted",
                                "error_message": "Balance exhausted.", "request_id": "mock-request"});
                            let _ = ws.send(Message::text(error.to_string())).await;
                            return;
                        }
                        if Some(n) == drop_at {
                            eprintln!("연결 {connection}: 문단 {n} 에서 일부러 끊음");
                            return;
                        }
                        // 바뀔 수 있는 글자를 먼저 보이고, 이어서 확정한다.
                        // 화자 셋이 돌아가며 말하고, 3번 화자는 가끔만 말한다.
                        let speaker = if n % 7 == 6 { "3" } else if n % 2 == 0 { "1" } else { "2" };
                        let (start, end) = (n as u64 * 3000, n as u64 * 3000 + 2500);
                        let pending = json!({"tokens": [{"text": SENTENCES[0], "is_final": false, "speaker": speaker}]});
                        let mut tokens: Vec<_> = SENTENCES
                            .iter()
                            .map(|s| json!({"text": s, "is_final": true, "speaker": speaker, "start_ms": start, "end_ms": end}))
                            .collect();
                        tokens.push(json!({"text": format!(" ({n})"), "is_final": true, "speaker": speaker, "start_ms": end, "end_ms": end}));
                        tokens.push(json!({"text": "<end>", "is_final": true}));
                        for body in [pending, json!({"tokens": tokens})] {
                            if ws.send(Message::text(body.to_string())).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            }
        });
    }
}
