mod audio;
mod doc;
mod import;
mod store;
mod stt;
mod summary;

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use chrono::{Local, TimeZone};
use doc::Doc;
use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};
use store::Meta;

slint::include_modules!();

/// 한 문단이 이보다 길어지면 문장이 끝나는 곳에서 끊는다 (바이트).
const LONG_PARAGRAPH: usize = 1200;

/// 진행 중인 녹음.
struct Live {
    id: String,
    started: Instant,
    mic: audio::Mic,
    model: Rc<VecModel<Line>>,
    /// 확정된 문단을 이어 쓴다. 앱이 죽어도 여기까지는 남는다.
    file: File,
    doc: Doc,
    /// 지금 문단에서 확정된 부분.
    cur: store::Line,
    /// 모델의 마지막 행이 지금 문단인지.
    open: bool,
    /// 지금 행을 연 시각. 확정된 글이 아직 없을 때 행에 보인다.
    open_ms: u64,
    /// 화자나 확정 문단이 바뀌어 화자 패널을 다시 그려야 한다.
    dirty: bool,
    /// 녹음 완료를 누른 시점의 길이(초).
    duration: Option<u64>,
    heard: bool,
    warned: bool,
}

impl Live {
    fn on_tokens(&mut self, finals: Vec<stt::Final>, pending: &str, pending_speaker: Option<String>) {
        let now = self.started.elapsed().as_millis() as u64;
        for token in finals {
            match token.text.as_str() {
                "<end>" => self.end_paragraph(),
                "<fin>" => {}
                text => {
                    if !self.cur.text.is_empty() && token.speaker.is_some() && token.speaker != self.cur.speaker {
                        self.end_paragraph();
                    }
                    let text = if self.cur.text.is_empty() { text.trim_start() } else { text }.replace('\n', " ");
                    if text.is_empty() {
                        continue;
                    }
                    let (start_ms, end_ms) = if token.end_ms > 0 { (token.start_ms, token.end_ms) } else { (now, now) };
                    if self.cur.text.is_empty() {
                        self.cur.speaker = token.speaker;
                        self.cur.start_ms = start_ms;
                        self.open_row(now);
                    }
                    self.cur.end_ms = end_ms.max(self.cur.start_ms);
                    self.cur.text.push_str(&text);
                    if self.cur.text.len() > LONG_PARAGRAPH && text.ends_with(['.', '?', '!']) {
                        self.end_paragraph();
                    }
                }
            }
        }

        let confirmed = !self.cur.text.is_empty();
        let pending = if confirmed { pending } else { pending.trim_start() };
        if !confirmed && pending.is_empty() {
            if self.open {
                self.model.remove(self.model.row_count() - 1);
                self.open = false;
            }
            return;
        }
        self.open_row(now);
        let (ms, speaker) = if confirmed { (self.cur.start_ms, self.cur.speaker.clone()) } else { (self.open_ms, pending_speaker) };
        self.set_last_row(ms, speaker.as_deref(), format!("{}{pending}", self.cur.text));
    }

    fn open_row(&mut self, now: u64) {
        if !self.open {
            self.open_ms = now;
            self.model.push(Line::default());
            self.open = true;
        }
    }

    fn set_last_row(&mut self, ms: u64, speaker: Option<&str>, text: String) {
        let known = self.doc.speakers.len();
        let speaker = self.doc.speaker_index(speaker);
        self.dirty |= self.doc.speakers.len() != known;
        self.model.set_row_data(self.model.row_count() - 1, Line { time: clock(ms / 1000).into(), text: text.into(), speaker });
    }

    fn end_paragraph(&mut self) {
        if self.cur.text.is_empty() {
            return;
        }
        let line = std::mem::take(&mut self.cur);
        let _ = self.file.write_all(line.encode().as_bytes());
        self.set_last_row(line.start_ms, line.speaker.as_deref(), line.text.clone());
        self.doc.lines.push(line);
        self.open = false;
        self.dirty = true;
    }
}

struct App {
    ui: AppWindow,
    rt: tokio::runtime::Runtime,
    config: store::Config,
    /// 최신순.
    records: Vec<(String, Meta)>,
    records_model: Rc<VecModel<RecordItem>>,
    selected: String,
    lines: Rc<VecModel<Line>>,
    /// 고른 기록의 문단·화자. 녹음 중인 기록을 고른 동안은 `live.doc` 을 쓴다.
    view: Doc,
    speakers_model: Rc<VecModel<Speaker>>,
    /// 녹음 중 화자 패널을 1초마다 다시 그리려고 세는 타이머 횟수.
    ticks: u32,
    live: Option<Live>,
    /// 가져온 파일을 받아쓰는 중인 기록. 다 받아쓴 뒤에야 디스크에 만든다.
    importing: HashSet<String>,
    /// 요약 중인 기록.
    summarizing: Option<String>,
    timer: Timer,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// UI 스레드에서 앱 상태를 쓴다.
fn app<R>(f: impl FnOnce(&mut App) -> R) -> R {
    APP.with(|a| f(a.borrow_mut().as_mut().expect("app is initialized")))
}

/// 백그라운드 작업의 결과를 UI 스레드로 넘긴다.
fn on_ui(f: impl FnOnce(&mut App) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || app(f));
}

fn clock(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m:02}:{s:02}") }
}

fn date(created: i64, format: &str) -> String {
    Local.timestamp_opt(created, 0).single().map(|t| t.format(format).to_string()).unwrap_or_default()
}

impl App {
    fn is_live(&self, id: &str) -> bool {
        self.live.as_ref().is_some_and(|l| l.id == id)
    }

    fn record_item(&self, id: &str, meta: &Meta) -> RecordItem {
        RecordItem {
            id: id.into(),
            title: meta.title.as_str().into(),
            meta: format!("{} · {}", date(meta.created, "%m월 %d일 %H:%M"), clock(meta.duration_secs)).into(),
            live: self.is_live(id),
            importing: self.importing.contains(id),
        }
    }

    fn show_records(&self) {
        self.records_model.set_vec(self.records.iter().map(|(id, m)| self.record_item(id, m)).collect::<Vec<_>>());
    }

    fn show_meta(&self, meta: &Meta) {
        let text = format!("{} · {}", date(meta.created, "%Y-%m-%d %H:%M"), clock(meta.duration_secs));
        self.ui.set_record_meta(text.into());
    }

    fn select(&mut self, id: &str) {
        let Some(meta) = self.records.iter().find(|(i, _)| i == id).map(|(_, m)| m.clone()) else {
            self.selected.clear();
            self.ui.set_selected_id(SharedString::new());
            return;
        };
        self.selected = id.to_string();
        let live = self.live.as_ref().filter(|l| l.id == id);
        self.lines = match live {
            Some(live) => live.model.clone(),
            None => {
                let mut doc = Doc::new(store::read_lines(id));
                let rows: Vec<Line> = (0..doc.lines.len())
                    .map(|i| {
                        let speaker = doc.lines[i].speaker.clone();
                        let line = &doc.lines[i];
                        Line { time: clock(line.start_ms / 1000).into(), text: line.text.as_str().into(), speaker: doc.speaker_index(speaker.as_deref()) }
                    })
                    .collect();
                self.view = doc;
                Rc::new(VecModel::from(rows))
            }
        };
        let is_live = live.is_some();
        self.ui.set_selected_id(id.into());
        self.ui.set_record_title(meta.title.as_str().into());
        self.show_meta(&meta);
        self.ui.set_lines(ModelRc::from(self.lines.clone()));
        self.ui.set_viewing_live(is_live);
        self.ui.set_viewing_importing(self.importing.contains(id));
        self.ui.set_summary(store::read_summary(id).into());
        self.ui.set_summarizing(self.summarizing.as_deref() == Some(id));
        self.ui.set_status(SharedString::new());
        self.show_speakers();
        if is_live {
            self.ui.invoke_follow_live();
        } else {
            self.ui.invoke_to_top();
        }
    }

    /// 고른 기록의 화자별 발언 비중과 타임라인을 다시 그린다.
    fn show_speakers(&self) {
        let Some((_, meta)) = self.records.iter().find(|(id, _)| *id == self.selected) else { return };
        let (doc, open, total_ms) = match &self.live {
            Some(live) if live.id == self.selected => {
                let total = live.duration.map_or_else(|| live.started.elapsed().as_millis() as u64, |secs| secs * 1000);
                (&live.doc, Some(&live.cur).filter(|cur| !cur.text.is_empty()), total)
            }
            _ => (&self.view, None, meta.duration_secs * 1000),
        };
        let (stats, total_ms) = doc.stats(open, total_ms);
        // 행을 제자리에서 고친다. 통째로 바꾸면 이름을 고치던 입력 칸이 사라진다.
        for (row, stat) in stats.iter().enumerate() {
            let parts: Vec<Part> = stat.parts.iter().map(|&(start, len)| Part { start, len }).collect();
            let speaker = Speaker {
                name: meta.speakers.get(&stat.key).cloned().unwrap_or_else(|| format!("화자 {}", stat.key)).into(),
                key: stat.key.as_str().into(),
                share: format!("{:.0}%", stat.share * 100.0).into(),
                time: clock(stat.spoken_ms / 1000).into(),
                parts: ModelRc::new(VecModel::from(parts)),
            };
            if row < self.speakers_model.row_count() {
                self.speakers_model.set_row_data(row, speaker);
            } else {
                self.speakers_model.push(speaker);
            }
        }
        while self.speakers_model.row_count() > stats.len() {
            self.speakers_model.remove(self.speakers_model.row_count() - 1);
        }
        let ticks: Vec<SharedString> = (0..=4).map(|i| clock(total_ms * i / 4 / 1000).into()).collect();
        self.ui.set_ticks(ModelRc::new(VecModel::from(ticks)));
    }

    /// 화자 이름을 바꾼다. 받아쓴 글의 이름표는 화자 목록을 따라가므로 함께 바뀐다.
    fn rename_speaker(&mut self, key: &str, name: &str) {
        let Some((id, meta)) = self.records.iter_mut().find(|(id, _)| *id == self.selected) else { return };
        let name = name.trim();
        if name.is_empty() {
            meta.speakers.remove(key);
        } else {
            meta.speakers.insert(key.to_string(), name.to_string());
        }
        let _ = store::save_meta(id, meta);
        if let Some(row) = self.speakers_model.iter().position(|s| s.key == key) {
            let mut speaker = self.speakers_model.row_data(row).expect("row exists");
            speaker.name = if name.is_empty() { format!("화자 {key}") } else { name.to_string() }.into();
            self.speakers_model.set_row_data(row, speaker);
        }
    }

    /// 고른 기록의 글. 화자가 있으면 이름을 붙인다.
    fn transcript_text(&self, with_time: bool) -> String {
        self.lines
            .iter()
            .map(|line| {
                let time = if with_time { format!("[{}] ", line.time) } else { String::new() };
                let name = self.speakers_model.row_data(line.speaker as usize).map(|s| format!("{}: ", s.name)).unwrap_or_default();
                format!("{time}{name}{}\n", line.text)
            })
            .collect()
    }

    fn api_key(&self) -> String {
        if self.config.soniox_api_key.is_empty() {
            std::env::var("SONIOX_API_KEY").unwrap_or_default()
        } else {
            self.config.soniox_api_key.clone()
        }
    }

    /// 받아쓰기에 쓸 키. 없으면 설정을 열어 안내한다.
    fn require_api_key(&mut self) -> Option<String> {
        let key = self.api_key();
        if key.is_empty() {
            self.open_settings();
            self.ui.set_status("받아쓰려면 설정에 Soniox API 키를 먼저 입력해 주세요.".into());
            return None;
        }
        Some(key)
    }

    fn toggle_record(&mut self) {
        if self.live.is_some() { self.stop_recording() } else { self.start_recording() }
    }

    fn start_recording(&mut self) {
        let Some(key) = self.require_api_key() else { return };
        let (tx, rx) = tokio::sync::mpsc::channel(audio::BUFFER_CHUNKS);
        let mic = match audio::Mic::start(tx) {
            Ok(mic) => mic,
            Err(e) => return self.ui.set_status(e.into()),
        };
        let now = Local::now();
        let id = now.format("%Y%m%d-%H%M%S").to_string();
        let meta = Meta { title: now.format("%m월 %d일 %H:%M 녹음").to_string(), created: now.timestamp(), ..Meta::default() };
        let file = match store::create(&id, &meta) {
            Ok(file) => file,
            Err(e) => {
                mic.stop();
                return self.ui.set_status(format!("기록을 저장할 수 없습니다: {e}").into());
            }
        };

        let stt_id = id.clone();
        self.rt.spawn(stt::run(key, mic.sample_rate, rx, move |event| {
            let id = stt_id.clone();
            on_ui(move |a| a.on_stt(&id, event));
        }));

        self.records.insert(0, (id.clone(), meta));
        self.live = Some(Live {
            id: id.clone(),
            started: Instant::now(),
            mic,
            model: Rc::new(VecModel::default()),
            file,
            doc: Doc::default(),
            cur: store::Line::default(),
            open: false,
            open_ms: 0,
            dirty: false,
            duration: None,
            heard: false,
            warned: false,
        });
        self.show_records();
        self.select(&id);
        self.ui.set_elapsed("00:00".into());
        self.ui.set_recording(true);
        self.timer.start(TimerMode::Repeated, Duration::from_millis(200), || app(|a| a.tick()));
    }

    /// 마이크를 끈다. 남은 소리의 받아쓰기가 끝나면 `finish` 가 불린다.
    fn stop_recording(&mut self) {
        if let Some(live) = &mut self.live {
            live.mic.stop();
            live.duration = Some(live.started.elapsed().as_secs());
            self.ui.set_finishing(true);
            self.ui.set_level(0.0);
        }
    }

    fn tick(&mut self) {
        let Some(live) = self.live.as_mut().filter(|l| l.duration.is_none()) else { return };
        let secs = live.started.elapsed().as_secs();
        let level = live.mic.take_level();
        live.heard |= level > 0.0;
        self.ui.set_elapsed(clock(secs).into());
        self.ui.set_level(level.sqrt());
        if live.mic.failed() {
            self.ui.set_status("마이크 연결이 끊겨 녹음을 마칩니다.".into());
            self.stop_recording();
        } else if !live.heard && !live.warned && secs >= 5 {
            // macOS 는 마이크 권한이 없으면 오류 없이 무음만 넘긴다.
            live.warned = true;
            self.ui.set_status("마이크 소리가 들어오지 않습니다. 시스템 설정 › 개인정보 보호 및 보안 › 마이크에서 이 앱을 허용했는지 확인해 주세요.".into());
        } else if live.heard && live.warned {
            live.warned = false;
            self.ui.set_status(SharedString::new());
        }
        // 녹음이 길어지는 만큼 타임라인의 눈금도 움직인다.
        self.ticks += 1;
        if self.ticks % 5 == 0 && self.is_live(&self.selected) {
            self.show_speakers();
        }
    }

    fn on_stt(&mut self, id: &str, event: stt::Event) {
        let Some(live) = self.live.as_mut().filter(|l| l.id == id) else { return };
        match event {
            stt::Event::Tokens { finals, pending, pending_speaker } => {
                live.on_tokens(finals, &pending, pending_speaker);
                if std::mem::take(&mut live.dirty) && self.selected == id {
                    self.show_speakers();
                }
            }
            stt::Event::Status(status) => self.ui.set_status(status.into()),
            stt::Event::Done(error) => self.finish(error),
        }
    }

    /// 녹음을 기록으로 마무리한다. 글은 이미 파일에 있으므로 길이만 적는다.
    fn finish(&mut self, error: Option<String>) {
        let Some(mut live) = self.live.take() else { return };
        live.mic.stop();
        live.end_paragraph();
        self.timer.stop();
        let duration = live.duration.unwrap_or_else(|| live.started.elapsed().as_secs());
        if let Some((_, meta)) = self.records.iter_mut().find(|(id, _)| *id == live.id) {
            meta.duration_secs = duration;
            let _ = store::save_meta(&live.id, meta);
            if self.selected == live.id {
                let meta = meta.clone();
                self.show_meta(&meta);
                self.ui.set_viewing_live(false);
                self.view = live.doc;
                self.show_speakers();
            }
        }
        self.ui.set_recording(false);
        self.ui.set_finishing(false);
        self.ui.set_level(0.0);
        self.ui.set_status(error.unwrap_or_default().into());
        self.show_records();
    }

    /// 녹음 파일을 Soniox 에 올려 받아쓴다. 끝날 때까지 목록에는 자리만 잡아 둔다.
    fn import_file(&mut self, path: PathBuf) {
        let Some(key) = self.require_api_key() else { return };
        let now = Local::now();
        let id = now.format("%Y%m%d-%H%M%S").to_string();
        let title = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        self.records.insert(0, (id.clone(), Meta { title, created: now.timestamp(), ..Meta::default() }));
        self.importing.insert(id.clone());
        self.show_records();
        self.select(&id);
        self.rt.spawn(async move {
            let result = import::transcribe(&key, &path).await;
            on_ui(move |a| a.on_import(&id, result));
        });
    }

    fn on_import(&mut self, id: &str, result: Result<import::Transcript, String>) {
        self.importing.remove(id);
        let Some(row) = self.records.iter().position(|(i, _)| i == id) else { return };
        let saved = result.and_then(|transcript| {
            let meta = &mut self.records[row].1;
            meta.duration_secs = transcript.duration_secs;
            let text: String = transcript.lines.iter().map(store::Line::encode).collect();
            store::create(id, meta).and_then(|mut file| file.write_all(text.as_bytes())).map_err(|e| format!("기록을 저장할 수 없습니다: {e}"))
        });
        if saved.is_err() {
            self.records.remove(row);
        }
        self.show_records();
        if self.selected == id {
            self.select(id);
        }
        if let Err(e) = saved {
            self.ui.set_status(e.into());
        }
    }

    fn rename(&mut self, title: &str) {
        let Some(row) = self.records.iter().position(|(id, _)| *id == self.selected) else { return };
        self.records[row].1.title = title.to_string();
        let (id, meta) = &self.records[row];
        let _ = store::save_meta(id, meta);
        self.records_model.set_row_data(row, self.record_item(id, meta));
    }

    fn delete_selected(&mut self) {
        let id = self.selected.clone();
        if id.is_empty() || self.is_live(&id) || self.importing.contains(&id) {
            return;
        }
        if let Err(e) = store::delete(&id) {
            return self.ui.set_status(format!("삭제하지 못했습니다: {e}").into());
        }
        self.records.retain(|(i, _)| *i != id);
        self.show_records();
        self.select("");
    }

    fn summarize(&mut self) {
        if self.summarizing.is_some() {
            return self.ui.set_status("다른 기록을 요약하는 중입니다. 끝난 뒤 다시 눌러 주세요.".into());
        }
        let transcript = self.transcript_text(true);
        if transcript.is_empty() {
            return self.ui.set_status("요약할 내용이 아직 없습니다.".into());
        }
        let id = self.selected.clone();
        self.summarizing = Some(id.clone());
        self.ui.set_summarizing(true);
        self.ui.set_status(SharedString::new());
        self.rt.spawn(async move {
            let result = summary::summarize(transcript).await;
            on_ui(move |a| a.on_summary(&id, result));
        });
    }

    fn on_summary(&mut self, id: &str, result: Result<String, String>) {
        self.summarizing = None;
        let selected = self.selected == id;
        if selected {
            self.ui.set_summarizing(false);
        }
        match result {
            Ok(summary) => {
                let _ = store::save_summary(id, &summary);
                if selected {
                    self.ui.set_summary(summary.into());
                }
            }
            Err(e) => self.ui.set_status(e.into()),
        }
    }

    fn copy(&self, text: String) {
        let copied = arboard::Clipboard::new().and_then(|mut c| c.set_text(text));
        self.ui.set_status(if copied.is_ok() { "복사했습니다." } else { "복사하지 못했습니다." }.into());
    }

    fn copy_transcript(&self) {
        self.copy(self.transcript_text(false));
    }

    fn open_settings(&mut self) {
        self.ui.set_api_key(self.config.soniox_api_key.as_str().into());
        self.ui.set_settings_open(true);
        self.check_claude();
    }

    fn check_claude(&self) {
        self.ui.set_claude_ok(true);
        self.ui.set_claude_status("확인하는 중…".into());
        self.rt.spawn_blocking(|| {
            let (ok, status) = summary::auth_status();
            on_ui(move |a| {
                a.ui.set_claude_ok(ok);
                a.ui.set_claude_status(status.into());
            });
        });
    }

    fn save_settings(&mut self, key: &str) {
        self.config.soniox_api_key = key.trim().to_string();
        match store::save_config(&self.config) {
            Ok(()) => {
                self.ui.set_settings_open(false);
                self.ui.set_status(SharedString::new());
            }
            Err(e) => self.ui.set_status(format!("설정을 저장하지 못했습니다: {e}").into()),
        }
    }
}

fn main() -> Result<(), slint::PlatformError> {
    let launched = Instant::now();
    let ui = AppWindow::new()?;

    // 개발용: 첫 화면이 그려질 때까지 걸린 시간을 잰다.
    if std::env::var_os("RECOSORI_TRACE_STARTUP").is_some() {
        let done = Cell::new(false);
        let _ = ui.window().set_rendering_notifier(move |state, _| {
            if matches!(state, slint::RenderingState::AfterRendering) && !done.replace(true) {
                eprintln!("first frame: {} ms", launched.elapsed().as_millis());
            }
        });
    }

    ui.on_toggle_record(|| app(|a| a.toggle_record()));
    // 파일 선택 창이 떠 있는 동안에도 타이머·STT 이벤트가 앱 상태를 쓰므로, 창은 app() 밖에서 연다.
    ui.on_import_file(|| {
        let picked = rfd::FileDialog::new()
            .set_title("받아쓸 녹음 파일")
            .add_filter("녹음 파일", &["m4a", "mp3", "wav", "mp4", "aac", "flac", "ogg", "webm", "aiff", "amr"])
            .pick_file();
        if let Some(path) = picked {
            app(|a| a.import_file(path));
        }
    });
    ui.on_select(|id| app(|a| a.select(&id)));
    ui.on_rename(|title| app(|a| a.rename(&title)));
    ui.on_rename_speaker(|key, name| app(|a| a.rename_speaker(&key, &name)));
    ui.on_delete_record(|| app(|a| a.delete_selected()));
    ui.on_summarize(|| app(|a| a.summarize()));
    ui.on_copy_transcript(|| app(|a| a.copy_transcript()));
    ui.on_copy_summary(|| app(|a| a.copy(a.ui.get_summary().into())));
    ui.on_open_settings(|| app(|a| a.open_settings()));
    ui.on_save_settings(|key| app(|a| a.save_settings(&key)));
    ui.on_claude_check(|| app(|a| a.check_claude()));
    ui.on_claude_login(|| {
        app(|a| {
            if let Err(e) = summary::open_login() {
                a.ui.set_claude_status(e.into());
            }
        })
    });
    ui.on_dismiss_status(|| app(|a| a.ui.set_status(SharedString::new())));

    let records_model = Rc::new(VecModel::default());
    ui.set_records(ModelRc::from(records_model.clone()));
    let speakers_model = Rc::new(VecModel::default());
    ui.set_speakers(ModelRc::from(speakers_model.clone()));
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("tokio runtime");
    APP.set(Some(App {
        ui,
        rt,
        config: store::load_config(),
        records: store::list(),
        records_model,
        selected: String::new(),
        lines: Rc::new(VecModel::default()),
        view: Doc::default(),
        speakers_model,
        ticks: 0,
        live: None,
        importing: HashSet::new(),
        summarizing: None,
        timer: Timer::default(),
    }));
    app(|a| a.show_records());

    // 개발용: 켜자마자 녹음을 시작하고 N초 뒤에 완료를 누른 것처럼 동작한다 (긴 녹음 시험).
    // RECOSORI_SELFTEST_SUMMARY 도 있으면 이어서 AI 요약까지 누른다.
    if let Some(secs) = std::env::var("RECOSORI_SELFTEST").ok().and_then(|s| s.parse().ok()) {
        Timer::single_shot(Duration::from_millis(300), || app(|a| a.toggle_record()));
        Timer::single_shot(Duration::from_secs(secs), || app(|a| a.toggle_record()));
        // RECOSORI_SELFTEST_SPEAKER 가 있으면 녹음을 마친 뒤 화자 1 의 이름을 그 값으로 바꾼다.
        if let Ok(name) = std::env::var("RECOSORI_SELFTEST_SPEAKER") {
            Timer::single_shot(Duration::from_secs(secs + 4), move || app(|a| a.rename_speaker("1", &name)));
        }
        if std::env::var_os("RECOSORI_SELFTEST_SUMMARY").is_some() {
            Timer::single_shot(Duration::from_secs(secs + 2), || app(|a| a.summarize()));
        }
    }

    // 개발용: 켜자마자 이 파일을 가져온다.
    if let Some(path) = std::env::var_os("RECOSORI_SELFTEST_IMPORT") {
        Timer::single_shot(Duration::from_millis(300), move || app(|a| a.import_file(path.into())));
    }

    let window = app(|a| a.ui.clone_strong());
    window.run()?;

    // 녹음 중에 창을 닫아도 기록은 남긴다.
    app(|a| a.finish(None));
    Ok(())
}

#[cfg(test)]
mod ui_tests {
    use super::*;
    use slint::platform::{Key, PointerEventButton, WindowEvent};

    fn send_mouse_click(ui: &AppWindow, x: f32, y: f32) {
        let position = slint::LogicalPosition::new(x, y);
        let button = PointerEventButton::Left;
        ui.window().dispatch_event(WindowEvent::PointerMoved { position });
        ui.window().dispatch_event(WindowEvent::PointerPressed { position, button });
        ui.window().dispatch_event(WindowEvent::PointerReleased { position, button });
    }

    fn send_key(ui: &AppWindow, text: impl Into<SharedString>) {
        let text = text.into();
        ui.window().dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        ui.window().dispatch_event(WindowEvent::KeyReleased { text });
    }

    /// 화자 이름 칸에 들어간 포커스는 Enter 를 누르거나 다른 곳을 누르면 풀려야 한다.
    #[test]
    fn speaker_name_input_releases_focus() {
        i_slint_backend_testing::init_no_event_loop();
        let ui = AppWindow::new().unwrap();
        ui.window().set_size(slint::LogicalSize::new(1080.0, 720.0));
        let record = RecordItem { id: "a".into(), title: "기록".into(), ..Default::default() };
        ui.set_records(ModelRc::new(VecModel::from(vec![record])));
        ui.set_selected_id("a".into());
        let speaker = Speaker { key: "1".into(), name: "화자 1".into(), ..Default::default() };
        ui.set_speakers(ModelRc::new(VecModel::from(vec![speaker])));
        ui.set_lines(ModelRc::new(VecModel::from(vec![Line { time: "00:00".into(), text: "안녕하세요".into(), speaker: 0 }])));
        ui.show().unwrap();

        // 이름 칸에 글자가 들어가면 rename-speaker 가 불린다. 포커스가 있는지를 이것으로 안다.
        let edits = Rc::new(Cell::new(0));
        ui.on_rename_speaker({
            let edits = edits.clone();
            move |_, _| edits.set(edits.get() + 1)
        });
        let typed = |ui: &AppWindow| {
            let before = edits.get();
            send_key(ui, "x");
            edits.get() > before
        };

        // 이름 칸의 세로 위치는 글꼴에 따라 달라서, 위에서부터 눌러 보며 찾는다.
        let name_y = (60..160).step_by(4).map(|y| y as f32).find(|&y| {
            send_mouse_click(&ui, 360.0, y);
            typed(&ui)
        });
        let name_y = name_y.expect("화자 이름 칸을 눌러 포커스를 줄 수 있어야 한다");

        for (what, x, y) in [("받아쓴 글 영역", 700.0, 500.0), ("사이드바 버튼", 130.0, 95.0), ("기록 목록의 행", 130.0, 150.0)] {
            send_mouse_click(&ui, 360.0, name_y);
            assert!(typed(&ui), "이름 칸을 다시 누르면 포커스가 들어와야 한다");
            send_mouse_click(&ui, x, y);
            assert!(!typed(&ui), "{what}을 누르면 포커스가 풀려야 한다");
        }

        send_mouse_click(&ui, 360.0, name_y);
        send_key(&ui, Key::Return);
        assert!(!typed(&ui), "Enter 를 누르면 포커스가 풀려야 한다");
    }
}
