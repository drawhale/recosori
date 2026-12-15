use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{Datelike, Local, Timelike};
use recosori::audio_file::{stream_realtime, FileDecoder};
use recosori::audio_mic::{Mic, MicControl};
use recosori::stt::soniox::SonioxAdapter;
use recosori::stt::{PcmFormat, SttAdapter, SttEvent};
use recosori::transcript::{self, Transcript};
use slint::{ModelRc, Timer, TimerMode, VecModel};
use serde::{Deserialize, Serialize};
use tokio::runtime::{Handle, Runtime};

slint::include_modules!();

const LANGUAGE_HINTS: [&str; 2] = ["ko", "en"];

/// 받아쓰기 한 건: 마이크 녹음 하나 또는 음성 파일 하나.
struct Session {
    /// 목록에서 지워져도 바뀌지 않는 번호. 백그라운드 작업은 이 번호로 회의를 찾는다.
    id: u64,
    /// 사이드바·헤더에 보이는 제목. 사용자가 바꿀 수 있다.
    title: String,
    /// 원본 파일 이름.
    source: String,
    /// 화자 라벨("1", "2", ...) → 사용자가 붙인 이름.
    speaker_names: HashMap<String, String>,
    /// 한 번 저장한 뒤로는 같은 파일을 덮어쓴다.
    saved_to: Option<PathBuf>,
    duration_ms: Option<u64>,
    progress_ms: u64,
    state: SessionState,
    error: Option<String>,
    transcript: Transcript,
    /// 파일 받아쓰기를 멈춘다.
    cancel: Arc<AtomicBool>,
    /// 마이크 녹음이면 일시 정지·끝내기 제어.
    mic: Option<Arc<MicControl>>,
    /// 마이크 녹음 wav 경로.
    audio_path: Option<PathBuf>,
}

impl Session {
    fn new(title: String, source: String) -> Self {
        Self {
            id: 0,
            title,
            source,
            speaker_names: HashMap::new(),
            saved_to: None,
            duration_ms: None,
            progress_ms: 0,
            state: SessionState::Running,
            error: None,
            transcript: Transcript::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            mic: None,
            audio_path: None,
        }
    }

    fn is_recording(&self) -> bool {
        self.state == SessionState::Running && self.mic.is_some()
    }
}

/// 백그라운드 작업이 고치고, UI 타이머가 dirty 일 때 다시 그린다.
#[derive(Default)]
struct Shared {
    sessions: Mutex<Vec<Session>>,
    dirty: AtomicBool,
    next_id: AtomicU64,
}

impl Shared {
    /// 이미 삭제된 회의면 아무것도 하지 않는다.
    fn update(&self, id: u64, f: impl FnOnce(&mut Session)) {
        if let Some(s) = self.sessions.lock().unwrap().iter_mut().find(|s| s.id == id) {
            f(s);
            self.dirty.store(true, Ordering::Relaxed);
        }
    }

    fn fail(&self, id: u64, message: String) {
        self.update(id, |s| {
            if s.state == SessionState::Running {
                s.state = SessionState::Failed;
            }
            s.error = Some(message);
            // 마이크 녹음이면 녹음도 끝내고, 그때까지 받아쓴 내용을 남긴다.
            if let Some(mic) = &s.mic {
                mic.stop.store(true, Ordering::Relaxed);
                if let Err(e) = save(s) {
                    s.error = Some(format!("{} / {e}", s.error.take().unwrap_or_default()));
                }
            }
        });
    }

    fn push(&self, mut session: Session) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        session.id = id;
        self.sessions.lock().unwrap().push(session);
        self.dirty.store(true, Ordering::Relaxed);
        id
    }
}

fn fmt_ms(ms: u64) -> String {
    let secs = ms / 1000;
    format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
}

fn fmt_duration(ms: u64) -> String {
    let secs = ms / 1000;
    match (secs / 3600, secs / 60 % 60, secs % 60) {
        (0, 0, s) => format!("{s}초"),
        (0, m, s) => format!("{m}분 {s}초"),
        (h, m, _) => format!("{h}시간 {m}분"),
    }
}

/// Soniox 화자 라벨 "1", "2", ... → 색 인덱스 0, 1, ...
fn speaker_index(label: &Option<String>) -> i32 {
    label.as_deref().and_then(|s| s.parse::<i32>().ok()).map_or(0, |n| (n - 1).max(0))
}

/// 화자 라벨을 이름표 키로. 화자 구분이 없으면 "".
fn speaker_key(label: &Option<String>) -> String {
    label.clone().unwrap_or_default()
}

fn speaker_name(label: &Option<String>, names: &HashMap<String, String>) -> String {
    if let Some(name) = names.get(&speaker_key(label)) {
        return name.clone();
    }
    label.as_deref().map_or("화자".into(), |s| format!("화자 {s}"))
}

fn to_ui(seg: &transcript::Segment, names: &HashMap<String, String>) -> Segment {
    Segment {
        key: speaker_key(&seg.speaker).into(),
        speaker: speaker_index(&seg.speaker),
        name: speaker_name(&seg.speaker, names).into(),
        time: fmt_ms(seg.start_ms as u64).into(),
        text: seg.text.clone().into(),
    }
}

/// 화자별 트랙: 말한 구간들과 발언 비율. 전체 길이는 파일 길이(모르면 진행 시간).
fn tracks(
    segments: &[transcript::Segment],
    live: Option<&transcript::Segment>,
    total_ms: u64,
    names: &HashMap<String, String>,
) -> Vec<Track> {
    let total = total_ms.max(1) as f32;
    let mut labels: Vec<Option<String>> = Vec::new();
    for s in segments.iter().chain(live) {
        if !labels.contains(&s.speaker) {
            labels.push(s.speaker.clone());
        }
    }
    labels.sort_by_key(|l| speaker_index(l));
    let talked = |label: &Option<String>| -> u64 {
        segments.iter().chain(live).filter(|s| &s.speaker == label).map(|s| s.end_ms.saturating_sub(s.start_ms) as u64).sum()
    };
    let sum = labels.iter().map(talked).sum::<u64>().max(1);
    labels
        .iter()
        .map(|label| {
            let parts: Vec<TrackPart> = segments
                .iter()
                .chain(live)
                .filter(|s| &s.speaker == label)
                .map(|s| TrackPart {
                    start: s.start_ms as f32 / total,
                    len: s.end_ms.saturating_sub(s.start_ms) as f32 / total,
                })
                .collect();
            Track {
                key: speaker_key(label).into(),
                speaker: speaker_index(label),
                name: speaker_name(label, names).into(),
                share: format!("{}%", talked(label) * 100 / sum).into(),
                speaking: live.is_some_and(|l| &l.speaker == label),
                parts: ModelRc::new(VecModel::from(parts)),
            }
        })
        .collect()
}

fn render(ui: &AppWindow, shared: &Shared) {
    let sessions = shared.sessions.lock().unwrap();
    // 사이드바는 최신 순. 화면 인덱스 i ↔ sessions[len-1-i]
    let meetings: Vec<Meeting> = sessions
        .iter()
        .rev()
        .enumerate()
        .map(|(i, s)| Meeting {
            section: if i == 0 { "최근".into() } else { "".into() },
            title: s.title.clone().into(),
            meta: match s.state {
                SessionState::Running if s.mic.is_some() => fmt_duration(s.progress_ms),
                SessionState::Running => match s.duration_ms {
                    Some(d) if d > 0 => format!("받아쓰는 중 · {}%", s.progress_ms * 100 / d),
                    _ => "받아쓰는 중".into(),
                },
                SessionState::Failed => "오류".into(),
                SessionState::Cancelled => "중지됨".into(),
                _ => s.duration_ms.map_or("완료".into(), fmt_duration),
            }
            .into(),
            live: s.is_recording(),
            running: s.state == SessionState::Running,
        })
        .collect();
    ui.set_meetings(ModelRc::new(VecModel::from(meetings)));
    ui.set_busy(sessions.iter().any(|s| s.state == SessionState::Running));
    // 녹음 중인 회의는 하나뿐이다. 사이드바와 컨트롤러가 같은 값을 본다.
    ui.set_recording(
        sessions
            .iter()
            .any(|s| s.is_recording() && !s.mic.as_ref().unwrap().paused.load(Ordering::Relaxed)),
    );

    let selected = ui.get_selected_meeting().max(0) as usize;
    let Some(s) = sessions.len().checked_sub(selected + 1).map(|i| &sessions[i]) else {
        ui.set_state(SessionState::Empty);
        ui.set_is_mic(false);
        ui.set_meeting_title("recosori".into());
        ui.set_subtitle("".into());
        ui.set_error_text("".into());
        ui.set_segments(ModelRc::default());
        ui.set_has_partial(false);
        ui.set_tracks(ModelRc::default());
        return;
    };

    let segments = s.transcript.segments();
    let live_parts = s.transcript.live_segments();
    // 받아쓰는 중인 조각이 여러 화자에 걸치면 한 줄로 이어서 보여 준다.
    let live = live_parts.last().map(|last| transcript::Segment {
        speaker: last.speaker.clone(),
        start_ms: live_parts[0].start_ms,
        end_ms: last.end_ms,
        text: live_parts.iter().map(|p| p.text.as_str()).collect::<Vec<_>>().join(" "),
    });

    ui.set_state(s.state);
    ui.set_is_mic(s.mic.is_some());
    ui.set_meeting_title(s.title.clone().into());
    let mut subtitle = vec![s.source.clone()];
    if let Some(d) = s.duration_ms {
        subtitle.push(fmt_duration(d));
    }
    subtitle.push("한국어·영어".into());
    ui.set_subtitle(subtitle.join(" · ").into());
    ui.set_error_text(s.error.clone().unwrap_or_default().into());
    ui.set_elapsed(match s.duration_ms {
        Some(d) => format!("{} / {}", fmt_ms(s.progress_ms), fmt_ms(d)),
        None => fmt_ms(s.progress_ms),
    }
    .into());
    let names = &s.speaker_names;
    ui.set_segments(ModelRc::new(VecModel::from(segments.iter().map(|g| to_ui(g, names)).collect::<Vec<_>>())));
    ui.set_has_partial(live.is_some());
    if let Some(l) = &live {
        ui.set_partial(to_ui(l, names));
    }
    let total = s.duration_ms.unwrap_or(s.progress_ms).max(s.progress_ms);
    ui.set_tracks(ModelRc::new(VecModel::from(tracks(&segments, live.as_ref(), total, names))));
}

/// transcripts/ 에 저장하는 JSON 한 건.
#[derive(Serialize, Deserialize)]
struct Saved {
    /// 제목 바꾸기를 넣기 전에 저장한 기록에는 없다.
    #[serde(default)]
    title: String,
    source: String,
    audio: Option<PathBuf>,
    duration_ms: Option<u64>,
    #[serde(default)]
    speaker_names: HashMap<String, String>,
    segments: Vec<transcript::Segment>,
}

/// 받아쓴 내용을 ~/Library/Application Support/recosori/transcripts/ 에 JSON 으로 저장한다.
fn save(session: &mut Session) -> Result<(), String> {
    let path = match &session.saved_to {
        Some(p) => p.clone(),
        None => {
            let stem = match &session.audio_path {
                Some(audio) => audio.file_stem().and_then(|s| s.to_str()).unwrap_or("recording").to_string(),
                None => Path::new(&session.source).file_stem().and_then(|s| s.to_str()).unwrap_or("transcript").to_string(),
            };
            data_dir("transcripts")?.join(format!("{stem}-{}.json", unix_now()))
        }
    };
    let body = Saved {
        title: session.title.clone(),
        source: session.source.clone(),
        audio: session.audio_path.clone(),
        duration_ms: session.duration_ms,
        speaker_names: session.speaker_names.clone(),
        segments: session.transcript.segments(),
    };
    std::fs::write(&path, serde_json::to_vec_pretty(&body).unwrap()).map_err(|e| format!("저장 실패: {e}"))?;
    session.saved_to = Some(path);
    Ok(())
}

/// 저장해 둔 기록 하나를 완료된 회의로 되살린다. 이름을 바꾸면 같은 파일에 다시 저장된다.
fn load(path: &Path) -> Result<Session, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let saved: Saved = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let title = match saved.title {
        t if t.is_empty() => Path::new(&saved.source).file_stem().map_or(saved.source.clone(), |n| n.to_string_lossy().into_owned()),
        t => t,
    };
    let mut session = Session::new(title, saved.source);
    session.state = SessionState::Done;
    session.speaker_names = saved.speaker_names;
    session.duration_ms = saved.duration_ms;
    session.progress_ms = saved.duration_ms.unwrap_or(0);
    session.audio_path = saved.audio;
    session.transcript = Transcript::from_segments(saved.segments);
    session.saved_to = Some(path.to_path_buf());
    Ok(session)
}

/// 앱을 시작할 때 transcripts/ 의 기록을 처음 저장한 순서대로 불러온다.
/// 파일 이름 끝의 숫자가 처음 저장한 시각이다 ("<이름>-<unix 초>.json").
fn load_saved(shared: &Shared) {
    let entries = match data_dir("transcripts").and_then(|dir| std::fs::read_dir(dir).map_err(|e| e.to_string())) {
        Ok(entries) => entries,
        Err(e) => {
            eprintln!("저장된 기록을 읽을 수 없습니다: {e}");
            return;
        }
    };
    let mut loaded: Vec<(u64, Session)> = Vec::new();
    for path in entries.flatten().map(|e| e.path()) {
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let saved_at = path
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| s.rsplit_once('-'))
            .and_then(|(_, t)| t.parse().ok())
            .unwrap_or(0);
        match load(&path) {
            Ok(session) => loaded.push((saved_at, session)),
            Err(e) => eprintln!("{} 을 불러오지 못했습니다: {e}", path.display()),
        }
    }
    loaded.sort_by_key(|(saved_at, _)| *saved_at);
    for (_, session) in loaded {
        shared.push(session);
    }
}

/// ~/Library/Application Support/recosori/<sub>/ (없으면 만든다)
fn data_dir(sub: &str) -> Result<PathBuf, String> {
    let home = std::env::var("HOME").map_err(|_| "HOME 을 알 수 없습니다".to_string())?;
    let dir = Path::new(&home).join("Library/Application Support/recosori").join(sub);
    std::fs::create_dir_all(&dir).map_err(|e| format!("저장 폴더를 만들 수 없습니다: {e}"))?;
    Ok(dir)
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// 클립보드에 넣을 대화 내용. 제목 한 줄 뒤에 "[00:00:07] 화자 이름: 내용" 줄이 이어진다.
fn transcript_text(session: &Session) -> String {
    let mut out = session.title.clone();
    out.push('\n');
    for seg in session.transcript.segments() {
        let name = speaker_name(&seg.speaker, &session.speaker_names);
        out.push_str(&format!("\n[{}] {}: {}", fmt_ms(seg.start_ms as u64), name, seg.text));
    }
    out.push('\n');
    out
}

/// 기록 파일(JSON)과 마이크 녹음 wav 를 지운다. 가져온 원본 음성 파일은 건드리지 않는다.
fn delete_files(session: &Session) -> Result<(), String> {
    for path in [&session.saved_to, &session.audio_path].into_iter().flatten() {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{} 을 지우지 못했습니다: {e}", path.display())),
        }
    }
    Ok(())
}

/// 이름을 바꾼 뒤, 이미 저장된 기록이면 다시 저장한다.
fn resave(session: &mut Session) {
    if session.saved_to.is_some() {
        session.error = save(session).err();
    }
}

fn start_file(path: PathBuf, shared: &Arc<Shared>, runtime: &Handle) {
    let source = path.file_name().map_or("파일".into(), |n| n.to_string_lossy().into_owned());
    let title = path.file_stem().map_or(source.clone(), |n| n.to_string_lossy().into_owned());
    let mut session = Session::new(title, source);
    let cancel = session.cancel.clone();

    let prepared = std::env::var("SONIOX_API_KEY")
        .map_err(|_| "SONIOX_API_KEY 가 없습니다. 프로젝트 루트의 .env 에 넣어 주세요.".to_string())
        .and_then(|key| FileDecoder::open(&path).map(|d| (key, d)));
    let (key, decoder) = match prepared {
        Ok(v) => v,
        Err(e) => {
            session.state = SessionState::Failed;
            session.error = Some(e);
            shared.sessions.lock().unwrap().push(session);
            shared.dirty.store(true, Ordering::Relaxed);
            return;
        }
    };
    session.duration_ms = decoder.duration_ms();
    let id = shared.push(session);

    let adapter = SonioxAdapter::new(key, runtime.clone(), &LANGUAGE_HINTS);
    let stream = adapter.start(PcmFormat { sample_rate: decoder.sample_rate(), channels: 1 });

    // 파일 → PCM → 실시간 속도로 전송
    {
        let shared = shared.clone();
        let audio = stream.audio;
        std::thread::spawn(move || {
            let result = stream_realtime(decoder, audio, &cancel, |ms| shared.update(id, |s| s.progress_ms = ms));
            if let Err(e) = result {
                shared.fail(id, e);
            }
        });
    }
    receive_events(id, stream.events, shared.clone(), runtime);
}

/// "12월 15일 오후 3:04 녹음"
fn recording_title() -> String {
    let now = Local::now();
    let (pm, hour) = now.hour12();
    format!(
        "{}월 {}일 {} {}:{:02} 녹음",
        now.month(),
        now.day(),
        if pm { "오후" } else { "오전" },
        hour,
        now.minute()
    )
}

fn start_mic(shared: &Arc<Shared>, runtime: &Handle) {
    let prepared = std::env::var("SONIOX_API_KEY")
        .map_err(|_| "SONIOX_API_KEY 가 없습니다. 프로젝트 루트의 .env 에 넣어 주세요.".to_string())
        .and_then(|key| Ok((key, Mic::open_default()?, data_dir("recordings")?)));
    let mut session = Session::new(recording_title(), "마이크".into());
    let (key, mic, dir) = match prepared {
        Ok(v) => v,
        Err(e) => {
            session.state = SessionState::Failed;
            session.error = Some(e);
            shared.push(session);
            return;
        }
    };
    let control = Arc::new(MicControl::default());
    let wav_path = dir.join(format!("{}.wav", unix_now()));
    session.source = format!("마이크 · {}", mic.name());
    session.mic = Some(control.clone());
    session.audio_path = Some(wav_path.clone());
    let id = shared.push(session);

    let adapter = SonioxAdapter::new(key, runtime.clone(), &LANGUAGE_HINTS);
    let stream = adapter.start(PcmFormat { sample_rate: mic.sample_rate(), channels: 1 });

    // 마이크 → wav 저장 + STT 전송
    {
        let shared = shared.clone();
        let progress = {
            let shared = shared.clone();
            move |ms| shared.update(id, |s| s.progress_ms = ms)
        };
        let recorder = mic.record(wav_path, stream.audio, control, progress);
        std::thread::spawn(move || match recorder.join() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => shared.fail(id, e),
            Err(_) => shared.fail(id, "녹음 스레드가 비정상 종료했습니다".into()),
        });
    }
    receive_events(id, stream.events, shared.clone(), runtime);
}

/// STT 이벤트를 받아 받아쓴 내용에 반영하고, 끝나면 저장한다.
fn receive_events(id: u64, mut events: tokio::sync::mpsc::Receiver<SttEvent>, shared: Arc<Shared>, runtime: &Handle) {
    runtime.spawn(async move {
        while let Some(event) = events.recv().await {
            match event {
                SttEvent::Tokens(tokens) => shared.update(id, |s| s.transcript.apply(tokens)),
                SttEvent::Finished => {
                    shared.update(id, |s| {
                        if s.state != SessionState::Running {
                            return; // 이미 오류로 끝남
                        }
                        s.state = if s.mic.is_none() && s.cancel.load(Ordering::Relaxed) {
                            SessionState::Cancelled
                        } else {
                            SessionState::Done
                        };
                        if s.mic.is_some() {
                            s.duration_ms = Some(s.progress_ms);
                        }
                        if let Err(e) = save(s) {
                            s.error = Some(e);
                        }
                    });
                    return;
                }
                SttEvent::Error(e) => {
                    shared.fail(id, e);
                    return;
                }
            }
        }
    });
}

/// 시스템 설정 › 손쉬운 사용 › 디스플레이 › '대비 증가'.
#[cfg(target_os = "macos")]
fn increase_contrast() -> bool {
    objc2_app_kit::NSWorkspace::sharedWorkspace().accessibilityDisplayShouldIncreaseContrast()
}

#[cfg(not(target_os = "macos"))]
fn increase_contrast() -> bool {
    false
}

fn main() -> Result<(), slint::PlatformError> {
    dotenvy::dotenv().ok();
    let runtime = Runtime::new().expect("tokio 런타임을 만들 수 없습니다");
    let shared = Arc::new(Shared::default());
    load_saved(&shared);
    let ui = AppWindow::new()?;
    render(&ui, &shared);

    {
        let ui_weak = ui.as_weak();
        let shared = shared.clone();
        let handle = runtime.handle().clone();
        ui.on_import_file(move || {
            if shared.sessions.lock().unwrap().iter().any(|s| s.state == SessionState::Running) {
                return;
            }
            let Some(path) = rfd::FileDialog::new()
                .set_title("받아쓸 음성 파일")
                .add_filter("음성 파일", &["m4a", "mp4", "mp3", "wav", "flac", "aac", "caf", "aiff"])
                .pick_file()
            else {
                return;
            };
            start_file(path, &shared, &handle);
            ui_weak.unwrap().set_selected_meeting(0);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let shared = shared.clone();
        let handle = runtime.handle().clone();
        ui.on_new_recording(move || {
            if shared.sessions.lock().unwrap().iter().any(|s| s.state == SessionState::Running) {
                return;
            }
            start_mic(&shared, &handle);
            ui_weak.unwrap().set_selected_meeting(0);
        });
    }
    {
        let shared = shared.clone();
        ui.on_toggle_recording(move || {
            let sessions = shared.sessions.lock().unwrap();
            if let Some(mic) = sessions.iter().find(|s| s.is_recording()).and_then(|s| s.mic.as_ref()) {
                mic.paused.fetch_xor(true, Ordering::Relaxed);
                shared.dirty.store(true, Ordering::Relaxed);
            }
        });
    }
    {
        let shared = shared.clone();
        ui.on_rename_session(move |display_index, title| {
            let title = title.trim().to_string();
            let mut sessions = shared.sessions.lock().unwrap();
            let Some(i) = sessions.len().checked_sub(display_index.max(0) as usize + 1) else { return };
            if !title.is_empty() && sessions[i].title != title {
                sessions[i].title = title;
                resave(&mut sessions[i]);
            }
            shared.dirty.store(true, Ordering::Relaxed);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let shared = shared.clone();
        ui.on_copy_transcript(move || {
            let selected = ui_weak.unwrap().get_selected_meeting().max(0) as usize;
            let mut sessions = shared.sessions.lock().unwrap();
            let Some(i) = sessions.len().checked_sub(selected + 1) else { return false };
            let text = transcript_text(&sessions[i]);
            match arboard::Clipboard::new().and_then(|mut c| c.set_text(text)) {
                Ok(()) => true,
                Err(e) => {
                    sessions[i].error = Some(format!("대화 내용을 복사하지 못했습니다: {e}"));
                    shared.dirty.store(true, Ordering::Relaxed);
                    false
                }
            }
        });
    }
    // 삭제는 확인 시트를 거친다. 시트가 떠 있는 동안 목록이 바뀔 수 있어, 고른 회의를 id 로 기억한다.
    let pending_delete: Rc<Cell<Option<u64>>> = Rc::default();
    {
        let ui_weak = ui.as_weak();
        let shared = shared.clone();
        let pending_delete = pending_delete.clone();
        ui.on_delete_session(move |display_index| {
            let sessions = shared.sessions.lock().unwrap();
            let Some(s) = sessions.len().checked_sub(display_index.max(0) as usize + 1).map(|i| &sessions[i]) else { return };
            // 받아쓰는 중인 회의는 지우지 않는다.
            if s.state == SessionState::Running {
                return;
            }
            pending_delete.set(Some(s.id));
            let ui = ui_weak.unwrap();
            ui.set_delete_name(s.title.clone().into());
            ui.set_confirming_delete(true);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let shared = shared.clone();
        ui.on_confirm_delete(move || {
            let ui = ui_weak.unwrap();
            ui.set_confirming_delete(false);
            let Some(id) = pending_delete.take() else { return };
            let mut sessions = shared.sessions.lock().unwrap();
            let Some(pos) = sessions.iter().position(|s| s.id == id) else { return };
            if sessions[pos].state == SessionState::Running {
                return;
            }
            if let Err(e) = delete_files(&sessions[pos]) {
                sessions[pos].error = Some(e);
                shared.dirty.store(true, Ordering::Relaxed);
                return;
            }
            sessions.remove(pos);
            // 화면 순서는 최신 순이라, 지운 항목보다 아래(더 오래된) 항목을 보고 있었으면 한 칸 위로 당긴다.
            let deleted = sessions.len() - pos;
            let selected = ui.get_selected_meeting().max(0) as usize;
            let selected = if selected > deleted { selected - 1 } else { selected };
            ui.set_selected_meeting(selected.min(sessions.len().saturating_sub(1)) as i32);
            shared.dirty.store(true, Ordering::Relaxed);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let shared = shared.clone();
        ui.on_rename_speaker(move |key, name| {
            let selected = ui_weak.unwrap().get_selected_meeting().max(0) as usize;
            let mut sessions = shared.sessions.lock().unwrap();
            let Some(i) = sessions.len().checked_sub(selected + 1) else { return };
            let s = &mut sessions[i];
            // 비우면 기본 이름("화자 N")으로 돌아간다.
            let name = name.trim();
            let changed = if name.is_empty() {
                s.speaker_names.remove(key.as_str()).is_some()
            } else {
                s.speaker_names.insert(key.to_string(), name.to_string()).as_deref() != Some(name)
            };
            if changed {
                resave(s);
            }
            shared.dirty.store(true, Ordering::Relaxed);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let shared = shared.clone();
        ui.on_stop(move || {
            let selected = ui_weak.unwrap().get_selected_meeting().max(0) as usize;
            let sessions = shared.sessions.lock().unwrap();
            if let Some(s) = sessions.len().checked_sub(selected + 1).map(|i| &sessions[i]) {
                match &s.mic {
                    Some(mic) => mic.stop.store(true, Ordering::Relaxed),
                    None => s.cancel.store(true, Ordering::Relaxed),
                }
            }
        });
    }

    ui.global::<Theme>().set_high_contrast(increase_contrast());
    let refresh = Timer::default();
    {
        let ui_weak = ui.as_weak();
        let shared = shared.clone();
        let mut last_selected = -1;
        refresh.start(TimerMode::Repeated, Duration::from_millis(150), move || {
            let ui = ui_weak.unwrap();
            // 앱이 켜져 있는 동안 '대비 증가'를 바꿔도 바로 따라간다.
            let high_contrast = increase_contrast();
            if ui.global::<Theme>().get_high_contrast() != high_contrast {
                ui.global::<Theme>().set_high_contrast(high_contrast);
            }
            let selected = ui.get_selected_meeting();
            if shared.dirty.swap(false, Ordering::Relaxed) || selected != last_selected {
                last_selected = selected;
                render(&ui, &shared);
            }
        });
    }

    ui.run()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcript_text_uses_speaker_names() {
        let mut session = Session::new("주간 회의".into(), "마이크".into());
        session.speaker_names.insert("1".into(), "김지훈".into());
        session.transcript = Transcript::from_segments(vec![
            transcript::Segment { speaker: Some("1".into()), start_ms: 0, end_ms: 900, text: "시작할게요.".into() },
            transcript::Segment { speaker: Some("2".into()), start_ms: 7_000, end_ms: 9_000, text: "네.".into() },
        ]);
        assert_eq!(transcript_text(&session), "주간 회의\n\n[00:00:00] 김지훈: 시작할게요.\n[00:00:07] 화자 2: 네.\n");
    }

    #[test]
    fn delete_files_removes_record_and_recording_only() {
        let dir = std::env::temp_dir().join(format!("recosori-delete-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (json, wav, original) = (dir.join("a.json"), dir.join("a.wav"), dir.join("meeting.m4a"));
        for p in [&json, &wav, &original] {
            std::fs::write(p, b"x").unwrap();
        }
        let mut session = Session::new("회의".into(), original.to_string_lossy().into_owned());
        session.saved_to = Some(json.clone());
        session.audio_path = Some(wav.clone());

        delete_files(&session).unwrap();
        assert!(!json.exists() && !wav.exists());
        assert!(original.exists(), "가져온 원본 파일은 남아야 한다");
        // 이미 없는 파일이면 오류로 보지 않는다.
        delete_files(&session).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
