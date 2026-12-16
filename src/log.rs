//! 문제 추적용 로컬 로그. 정상 동작은 파일에 남기지 않는다.
//!
//! 평소의 주요 동작(녹음 시작, 일시정지, 연결 등)은 메모리에 "발자취"로만 들고 있다가,
//! 문제가 생기면 그 직전 발자취와 함께 한 줄(JSON)로 적는다. 그래서 파일에는 문제와 그 앞뒤 맥락만 쌓인다.
//!
//! 위치: `~/Library/Logs/Recosori/recosori.log`. 1MB 를 넘으면 `recosori.log.1` 로 넘기고 새로 쓴다.
//! 받아쓴 글, 파일 이름, API 키는 적지 않는다.

use std::collections::VecDeque;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Instant;

use chrono::Local;
use serde_json::{Map, Value, json};

/// 들고 있는 발자취 수. 문제 하나에 딸려 기록되는 최대 맥락이다.
const TRAIL: usize = 40;
const MAX_BYTES: u64 = 1_000_000;

struct Logger {
    dir: PathBuf,
    started: Instant,
    trail: VecDeque<Value>,
}

static LOGGER: Mutex<Option<Logger>> = Mutex::new(None);

fn now() -> String {
    Local::now().format("%Y-%m-%dT%H:%M:%S%.3f%:z").to_string()
}

/// `fields` 는 JSON 객체여야 한다. 그 항목들을 `entry` 에 펼쳐 넣는다.
fn with_fields(mut entry: Map<String, Value>, fields: Value) -> Map<String, Value> {
    if let Value::Object(fields) = fields {
        entry.extend(fields);
    }
    entry
}

impl Logger {
    fn new(dir: PathBuf) -> Self {
        Self { dir, started: Instant::now(), trail: VecDeque::new() }
    }

    fn trail(&mut self, event: &str, fields: Value) {
        if self.trail.len() == TRAIL {
            self.trail.pop_front();
        }
        let entry = Map::from_iter([("ts".to_string(), json!(now())), ("event".to_string(), json!(event))]);
        self.trail.push_back(Value::Object(with_fields(entry, fields)));
    }

    /// 문제 하나를 적는다. 그동안의 발자취를 함께 적고 비운다.
    fn problem(&mut self, level: &str, event: &str, fields: Value) {
        let entry = Map::from_iter([
            ("ts".to_string(), json!(now())),
            ("level".to_string(), json!(level)),
            ("event".to_string(), json!(event)),
            ("version".to_string(), json!(env!("CARGO_PKG_VERSION"))),
            ("pid".to_string(), json!(std::process::id())),
            ("uptime_s".to_string(), json!(self.started.elapsed().as_secs())),
        ]);
        let mut entry = with_fields(entry, fields);
        entry.insert("trail".to_string(), Value::Array(self.trail.drain(..).collect()));

        // 로그를 못 쓰는 문제는 알릴 곳이 없다. 앱은 계속 돈다.
        let path = self.dir.join("recosori.log");
        let _ = fs::create_dir_all(&self.dir);
        if fs::metadata(&path).is_ok_and(|m| m.len() > MAX_BYTES) {
            let _ = fs::rename(&path, self.dir.join("recosori.log.1"));
        }
        if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(file, "{}", Value::Object(entry));
        }
    }
}

fn with_logger(f: impl FnOnce(&mut Logger)) {
    if let Some(logger) = LOGGER.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        f(logger);
    }
}

/// 로그를 켜고, 패닉도 로그에 남기게 한다.
pub fn init() {
    let dir = PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join("Library/Logs/Recosori");
    *LOGGER.lock().unwrap_or_else(|e| e.into_inner()) = Some(Logger::new(dir));
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        error("panic", json!({ "message": info.to_string() }));
        default_hook(info);
    }));
}

/// 정상 동작의 발자취. 파일에 쓰지 않고, 다음 문제가 기록될 때 함께 나간다.
pub fn trail(event: &str, fields: Value) {
    with_logger(|l| l.trail(event, fields));
}

/// 앱이 스스로 넘긴 문제 (다시 연결, 입력 없음 등).
pub fn warn(event: &str, fields: Value) {
    with_logger(|l| l.problem("warn", event, fields));
}

/// 사용자의 작업이 실패하거나 중단된 문제.
pub fn error(event: &str, fields: Value) {
    with_logger(|l| l.problem("error", event, fields));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(dir: &PathBuf) -> Vec<Value> {
        let text = fs::read_to_string(dir.join("recosori.log")).unwrap_or_default();
        text.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    #[test]
    fn writes_only_problems_with_the_trail_before_them() {
        let dir = std::env::temp_dir().join(format!("recosori-log-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut logger = Logger::new(dir.clone());

        logger.trail("record_start", json!({ "record": "r1" }));
        logger.trail("pause", json!({}));
        assert!(lines(&dir).is_empty(), "정상 동작만으로는 파일을 만들지 않는다");

        logger.problem("error", "stt_fatal", json!({ "reason": "402" }));
        logger.problem("warn", "mic_no_input", json!({}));
        let written = lines(&dir);
        assert_eq!(written.len(), 2);
        assert_eq!((written[0]["level"].as_str(), written[0]["event"].as_str()), (Some("error"), Some("stt_fatal")));
        assert_eq!(written[0]["reason"], "402");
        let trail: Vec<_> = written[0]["trail"].as_array().unwrap().iter().map(|t| t["event"].as_str().unwrap()).collect();
        assert_eq!(trail, ["record_start", "pause"]);
        assert_eq!(written[0]["trail"][0]["record"], "r1");
        assert!(written[1]["trail"].as_array().unwrap().is_empty(), "이미 적은 발자취는 다시 적지 않는다");

        for i in 0..TRAIL + 5 {
            logger.trail("tick", json!({ "i": i }));
        }
        assert_eq!(logger.trail.len(), TRAIL);
        assert_eq!(logger.trail[0]["i"], 5);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotates_a_large_file() {
        let dir = std::env::temp_dir().join(format!("recosori-log-rotate-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("recosori.log"), vec![b'x'; MAX_BYTES as usize + 1]).unwrap();
        Logger::new(dir.clone()).problem("error", "after_rotate", json!({}));
        assert_eq!(lines(&dir).len(), 1);
        assert!(fs::metadata(dir.join("recosori.log.1")).unwrap().len() > MAX_BYTES);
        let _ = fs::remove_dir_all(&dir);
    }
}
