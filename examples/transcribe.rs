//! 화면 없이 음성 파일을 Soniox 로 받아쓴다. 연동 확인용.
//!   cargo run --example transcribe -- <파일 경로>
//! 프로젝트 루트의 .env 에 SONIOX_API_KEY 가 있어야 한다.

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

use recosori::audio_file::{stream_realtime, FileDecoder};
use recosori::stt::soniox::SonioxAdapter;
use recosori::stt::{PcmFormat, SttAdapter, SttEvent};
use recosori::transcript::Transcript;

#[tokio::main]
async fn main() -> Result<(), String> {
    dotenvy::dotenv().ok();
    let path: PathBuf = std::env::args().nth(1).ok_or("사용법: transcribe <파일>")?.into();
    let key = std::env::var("SONIOX_API_KEY").map_err(|_| "SONIOX_API_KEY 가 없습니다")?;

    let decoder = FileDecoder::open(&path)?;
    eprintln!(
        "{} · {} Hz · {:?} ms",
        path.display(),
        decoder.sample_rate(),
        decoder.duration_ms()
    );
    let adapter = SonioxAdapter::new(key, tokio::runtime::Handle::current(), &["ko", "en"]);
    let mut stream = adapter.start(PcmFormat { sample_rate: decoder.sample_rate(), channels: 1 });

    let audio = stream.audio;
    let feeder = std::thread::spawn(move || stream_realtime(decoder, audio, &AtomicBool::new(false), |_| {}));

    let mut transcript = Transcript::default();
    let mut printed = 0;
    while let Some(event) = stream.events.recv().await {
        match event {
            SttEvent::Tokens(tokens) => {
                transcript.apply(tokens);
                let segments = transcript.segments();
                // 마지막 문단은 아직 이어질 수 있으므로, 그 앞까지만 출력한다.
                while printed + 1 < segments.len() {
                    print_segment(&segments[printed]);
                    printed += 1;
                }
            }
            SttEvent::Finished => {
                for s in &transcript.segments()[printed..] {
                    print_segment(s);
                }
                eprintln!("완료");
                break;
            }
            SttEvent::Error(e) => return Err(e),
        }
    }
    feeder.join().map_err(|_| "전송 스레드 패닉")??;
    Ok(())
}

fn print_segment(s: &recosori::transcript::Segment) {
    let secs = s.start_ms / 1000;
    println!(
        "[{:02}:{:02}] 화자 {}: {}",
        secs / 60,
        secs % 60,
        s.speaker.as_deref().unwrap_or("?"),
        s.text
    );
}
