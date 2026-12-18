mod audio;
mod doc;
mod import;
mod log;
mod player;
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
use serde_json::json;
use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};
use store::Meta;

slint::include_modules!();

/// 녹음 컨트롤러의 파형 막대 수.
const LEVEL_BARS: usize = 34;

/// 한 문단이 이보다 길어지면 문장이 끝나는 곳에서 끊는다 (바이트).
const LONG_PARAGRAPH: usize = 1200;

/// 진행 중인 녹음.
struct Live {
    id: String,
    /// 지금까지 녹음한 길이(ms). 일시정지한 동안은 세지 않는다.
    active_ms: u64,
    /// 녹음을 시작하거나 재개한 시각. 일시정지 중이면 None.
    resumed: Option<Instant>,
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
    /// 받아쓴 글을 파일에 쓰지 못했다. 같은 오류를 문단마다 로그에 남기지 않으려고 기억한다.
    write_failed: bool,
    /// 녹음 완료를 누른 시점의 길이(초).
    duration: Option<u64>,
    heard: bool,
    warned: bool,
}

impl Live {
    fn elapsed_ms(&self) -> u64 {
        self.active_ms + self.resumed.map_or(0, |since| since.elapsed().as_millis() as u64)
    }

    fn on_tokens(&mut self, finals: Vec<stt::Final>, pending: &str, pending_speaker: Option<String>) {
        let now = self.elapsed_ms();
        for token in finals {
            match token.text.as_str() {
                // <end> 는 발화 끝, <fin> 은 일시정지하며 요청한 확정이 끝났다는 표시.
                "<end>" | "<fin>" => self.end_paragraph(),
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
        let row = Line { time: clock(ms / 1000).into(), start_ms: ms as i32, text: text.into(), speaker };
        self.model.set_row_data(self.model.row_count() - 1, row);
    }

    fn end_paragraph(&mut self) {
        if self.cur.text.is_empty() {
            return;
        }
        let line = std::mem::take(&mut self.cur);
        if let Err(e) = self.file.write_all(line.encode().as_bytes()) {
            if !std::mem::replace(&mut self.write_failed, true) {
                log::error("transcript_write_failed", json!({ "record": self.id, "error": e.to_string() }));
            }
        }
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
    /// 최근 마이크 입력 크기. 녹음 컨트롤러의 파형.
    levels: Rc<VecModel<f32>>,
    /// 녹음 중 화자 패널을 1초마다 다시 그리려고 세는 타이머 횟수.
    ticks: u32,
    live: Option<Live>,
    /// 가져온 파일을 받아쓰는 중인 기록. 다 받아쓴 뒤에야 디스크에 만든다.
    importing: HashSet<String>,
    /// 요약 중인 기록.
    summarizing: Option<String>,
    timer: Timer,
    /// 설정 창의 마이크 목록. 0 번은 시스템 기본(빈 이름)이다.
    mics: Vec<String>,
    /// 고른 기록의 녹음 원본. 원본이 없거나 녹음 중인 기록이면 None.
    player: Option<player::Player>,
    /// 재생하는 동안 위치 표시를 고친다.
    play_timer: Timer,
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

/// 목록에서 `id` 를 지운 뒤 고를 기록: 바로 아래 항목. 맨 아래였으면 None.
fn next_after_delete(records: &[(String, Meta)], id: &str) -> Option<String> {
    let row = records.iter().position(|(i, _)| i == id)?;
    records.get(row + 1).map(|(i, _)| i.clone())
}

/// 로그 항목에 값 하나를 더한다.
fn log_with(mut fields: serde_json::Value, key: &str, value: &str) -> serde_json::Value {
    fields[key] = json!(value);
    fields
}

fn clock(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m:02}:{s:02}") }
}

/// 기록 머리글의 "일시 · 길이".
fn meta_line(meta: &Meta) -> String {
    format!("{} · {}", date(meta.created, "%Y-%m-%d %H:%M"), clock(meta.duration_secs))
}

/// 요약 복사에 쓰는 글: 제목, 일시 · 길이, 빈 줄, 요약.
fn summary_clip(meta: &Meta, summary: &str) -> String {
    format!("{}\n{}\n\n{}", meta.title, meta_line(meta), summary.trim_end())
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
        self.ui.set_record_meta(meta_line(meta).into());
    }

    fn select(&mut self, id: &str) {
        let Some(meta) = self.records.iter().find(|(i, _)| i == id).map(|(_, m)| m.clone()) else {
            self.open_player(id, true);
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
                        Line {
                            time: clock(line.start_ms / 1000).into(),
                            start_ms: line.start_ms as i32,
                            text: line.text.as_str().into(),
                            speaker: doc.speaker_index(speaker.as_deref()),
                        }
                    })
                    .collect();
                self.view = doc;
                Rc::new(VecModel::from(rows))
            }
        };
        let is_live = live.is_some();
        self.open_player(id, is_live);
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

    /// 고른 기록의 원본을 연다. 하던 재생은 멈춘다. 녹음 중인 기록은 파일을 쓰는 중이라 열지 않는다.
    fn open_player(&mut self, id: &str, live: bool) {
        self.player = None;
        self.play_timer.stop();
        let path = store::audio_path(id);
        if !live && path.is_file() {
            match player::Player::open(&path) {
                Ok(player) => self.player = Some(player),
                Err(e) => log::warn("audio_open_failed", json!({ "record": id, "error": e })),
            }
        }
        self.ui.set_has_audio(self.player.is_some());
        let len = self.player.as_ref().map_or(0, |p| p.duration_ms());
        self.ui.set_play_len(len as f32 / 1000.0);
        self.ui.set_play_len_text(clock(len / 1000).into());
        self.show_play_pos();
    }

    /// 재생 위치와 재생 여부를 화면에 옮긴다. 끝까지 재생해 멈췄으면 타이머도 멈춘다.
    fn show_play_pos(&mut self) {
        let (pos, playing) = self.player.as_ref().map_or((0, false), |p| (p.pos_ms(), p.is_playing()));
        self.ui.set_play_pos(pos as f32 / 1000.0);
        self.ui.set_play_pos_text(clock(pos / 1000).into());
        self.ui.set_playing(playing);
        if !playing {
            self.play_timer.stop();
        }
    }

    fn set_playing(&mut self, playing: bool) {
        let Some(player) = self.player.as_mut() else { return };
        if let Err(e) = player.set_playing(playing) {
            log::error("playback_failed", json!({ "record": self.selected, "error": e }));
            self.ui.set_status(e.into());
        }
        if player.is_playing() {
            self.play_timer.start(TimerMode::Repeated, Duration::from_millis(200), || app(|a| a.show_play_pos()));
        }
        self.show_play_pos();
    }

    fn toggle_play(&mut self) {
        let playing = self.player.as_ref().is_some_and(|p| p.is_playing());
        self.set_playing(!playing);
    }

    fn seek(&mut self, ms: u64) {
        if let Some(player) = &self.player {
            player.seek_ms(ms);
        }
        self.show_play_pos();
    }

    /// 문단 시각을 눌렀을 때: 그 자리부터 재생한다.
    fn play_from(&mut self, ms: u64) {
        self.seek(ms);
        self.set_playing(true);
    }

    /// 고른 기록의 화자별 발언 비중과 타임라인을 다시 그린다.
    fn show_speakers(&self) {
        let Some((_, meta)) = self.records.iter().find(|(id, _)| *id == self.selected) else { return };
        let (doc, open, total_ms) = match &self.live {
            Some(live) if live.id == self.selected => {
                let total = live.duration.map_or_else(|| live.elapsed_ms(), |secs| secs * 1000);
                (&live.doc, Some(&live.cur).filter(|cur| !cur.text.is_empty()), total)
            }
            _ => (&self.view, None, meta.duration_secs * 1000),
        };
        let (stats, total_ms) = doc.stats(open, total_ms);
        // 행을 제자리에서 고친다. 통째로 바꾸면 이름을 고치던 입력 칸이 사라진다.
        for (row, stat) in stats.iter().enumerate() {
            let parts: Vec<Part> = stat.parts.iter().map(|&(start, len, strength)| Part { start, len, strength }).collect();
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
        if let Some(live) = &self.live {
            log::trail("stop_pressed", json!({ "record": live.id, "elapsed_ms": live.elapsed_ms() }));
            self.stop_recording();
        } else {
            self.start_recording();
        }
    }

    fn start_recording(&mut self) {
        let Some(key) = self.require_api_key() else { return };
        let now = Local::now();
        let id = now.format("%Y%m%d-%H%M%S").to_string();
        let meta = Meta { title: now.format("%m월 %d일 %H:%M 녹음").to_string(), created: now.timestamp(), ..Meta::default() };
        let file = match store::create(&id, &meta) {
            Ok(file) => file,
            Err(e) => {
                log::error("record_create_failed", json!({ "record": id, "error": e.to_string() }));
                return self.ui.set_status(format!("기록을 저장할 수 없습니다: {e}").into());
            }
        };
        let (tx, rx) = tokio::sync::mpsc::channel(audio::BUFFER_CHUNKS);
        let mic = match audio::Mic::start(tx, &store::audio_path(&id), &self.config.mic) {
            Ok(mic) => mic,
            Err(e) => {
                log::error("mic_open_failed", json!({ "error": e }));
                // 아무것도 녹음하지 않았으니 만든 기록 폴더는 지운다.
                if let Err(e) = store::delete(&id) {
                    log::warn("record_cleanup_failed", json!({ "record": id, "error": e.to_string() }));
                }
                return self.ui.set_status(e.into());
            }
        };

        log::trail("record_start", json!({ "record": id, "sample_rate": mic.sample_rate }));
        let fell_back = mic.fell_back;
        let stt_id = id.clone();
        self.rt.spawn(stt::run(key, mic.sample_rate, rx, move |event| {
            let id = stt_id.clone();
            on_ui(move |a| a.on_stt(&id, event));
        }));

        self.records.insert(0, (id.clone(), meta));
        self.live = Some(Live {
            id: id.clone(),
            active_ms: 0,
            resumed: Some(Instant::now()),
            mic,
            model: Rc::new(VecModel::default()),
            file,
            doc: Doc::default(),
            cur: store::Line::default(),
            open: false,
            open_ms: 0,
            dirty: false,
            write_failed: false,
            duration: None,
            heard: false,
            warned: false,
        });
        self.show_records();
        self.select(&id);
        self.ui.set_elapsed("00:00".into());
        self.ui.set_recording(true);
        self.ui.set_paused(false);
        self.levels.set_vec(vec![0.0; LEVEL_BARS]);
        self.timer.start(TimerMode::Repeated, Duration::from_millis(100), || app(|a| a.tick()));
        if fell_back {
            let message = format!("설정한 마이크({})를 찾지 못해 기본 마이크로 녹음합니다.", self.config.mic);
            self.ui.set_status(message.into());
        }
    }

    /// 마이크를 끈다. 남은 소리의 받아쓰기가 끝나면 `finish` 가 불린다.
    fn stop_recording(&mut self) {
        if let Some(live) = &mut self.live {
            live.mic.stop();
            live.duration = Some(live.elapsed_ms() / 1000);
            self.ui.set_finishing(true);
        }
    }

    /// 일시정지하거나 재개한다. 일시정지 중의 소리는 녹음하지 않는다.
    fn toggle_pause(&mut self) {
        let Some(live) = self.live.as_mut().filter(|l| l.duration.is_none()) else { return };
        match live.resumed.take() {
            Some(since) => live.active_ms += since.elapsed().as_millis() as u64,
            None => live.resumed = Some(Instant::now()),
        }
        let paused = live.resumed.is_none();
        log::trail(if paused { "pause" } else { "resume" }, json!({ "record": live.id, "elapsed_ms": live.elapsed_ms() }));
        live.mic.set_paused(paused);
        self.ui.set_paused(paused);
    }

    fn tick(&mut self) {
        let Some(live) = self.live.as_mut().filter(|l| l.duration.is_none()) else { return };
        let secs = live.elapsed_ms() / 1000;
        let level = if live.resumed.is_some() { live.mic.take_level() } else { 0.0 };
        live.heard |= level > 0.0;
        self.ui.set_elapsed(clock(secs).into());
        // 파형은 왼쪽으로 흐른다. 말소리 크기가 잘 보이게 키워서 그린다.
        self.levels.remove(0);
        self.levels.push((level.sqrt() * 1.6).min(1.0));
        if live.mic.failed() {
            log::error("recording_auto_stopped", json!({ "record": live.id, "reason": "mic_failed", "elapsed_ms": live.elapsed_ms() }));
            self.ui.set_status("마이크 연결이 끊겨 녹음을 마칩니다.".into());
            self.stop_recording();
        } else if !live.heard && !live.warned && secs >= 5 {
            // macOS 는 마이크 권한이 없으면 오류 없이 무음만 넘긴다.
            live.warned = true;
            log::warn("mic_no_input", json!({ "record": live.id, "elapsed_ms": live.elapsed_ms() }));
            self.ui.set_status("마이크 소리가 들어오지 않습니다. 시스템 설정 › 개인정보 보호 및 보안 › 마이크에서 이 앱을 허용했는지 확인해 주세요.".into());
        } else if live.heard && live.warned {
            live.warned = false;
            self.ui.set_status(SharedString::new());
        }
        // 녹음이 길어지는 만큼 타임라인의 눈금도 움직인다.
        self.ticks += 1;
        if self.ticks % 10 == 0 && self.is_live(&self.selected) {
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
        let duration = live.duration.unwrap_or_else(|| live.elapsed_ms() / 1000);
        let context = json!({
            "record": live.id,
            "duration_s": duration,
            "paragraphs": live.doc.lines.len(),
            // 사용자가 완료를 누르지 않았는데 끝났다면 false 다.
            "stop_requested": live.duration.is_some(),
        });
        match &error {
            Some(reason) => log::error("recording_ended_with_error", log_with(context, "reason", reason)),
            None => log::trail("record_finished", context),
        }
        if let Some((_, meta)) = self.records.iter_mut().find(|(id, _)| *id == live.id) {
            meta.duration_secs = duration;
            if let Err(e) = store::save_meta(&live.id, meta) {
                log::error("meta_save_failed", json!({ "record": live.id, "error": e.to_string() }));
            }
            if self.selected == live.id {
                let meta = meta.clone();
                self.show_meta(&meta);
                self.ui.set_viewing_live(false);
                self.view = live.doc;
                self.show_speakers();
                // 마이크를 껐으니 원본 파일도 다 썼다. 이제 재생할 수 있다.
                self.open_player(&live.id, false);
            }
        }
        self.ui.set_recording(false);
        self.ui.set_finishing(false);
        self.ui.set_paused(false);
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
        let ext = path.extension().map(|e| e.to_string_lossy().into_owned());
        let size = std::fs::metadata(&path).map(|m| m.len()).ok();
        log::trail("import_start", json!({ "record": id, "ext": ext, "size_bytes": size }));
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
        if let Err(e) = &saved {
            log::error("import_failed", json!({ "record": id, "error": e }));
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
        let id = self.selected.clone();
        self.rename_record(&id, title);
    }

    /// 사이드바에서 고친 이름. 빈 이름은 받지 않는다.
    fn rename_record(&mut self, id: &str, title: &str) {
        let Some(row) = self.records.iter().position(|(i, _)| i == id) else { return };
        if title.trim().is_empty() {
            return;
        }
        self.records[row].1.title = title.to_string();
        let (id, meta) = &self.records[row];
        let _ = store::save_meta(id, meta);
        self.records_model.set_row_data(row, self.record_item(id, meta));
        if *id == self.selected && self.ui.get_record_title() != title {
            self.ui.set_record_title(title.into());
        }
    }

    fn delete_selected(&mut self) {
        let id = self.selected.clone();
        if id.is_empty() || self.is_live(&id) || self.importing.contains(&id) {
            return;
        }
        // 재생 중이던 원본 파일을 놓고 지운다.
        self.open_player(&id, true);
        if let Err(e) = store::delete(&id) {
            self.open_player(&id, false);
            return self.ui.set_status(format!("삭제하지 못했습니다: {e}").into());
        }
        let next = next_after_delete(&self.records, &id);
        self.records.retain(|(i, _)| *i != id);
        self.show_records();
        // 지운 항목 바로 아래 기록을 고른다. 아래에 없으면 빈 화면.
        self.select(next.as_deref().unwrap_or(""));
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
                if let Err(e) = store::save_summary(id, &summary) {
                    log::error("summary_save_failed", json!({ "record": id, "error": e.to_string() }));
                }
                if selected {
                    self.ui.set_summary(summary.into());
                }
            }
            Err(e) => {
                log::error("summary_failed", json!({ "record": id, "error": e }));
                self.ui.set_status(e.into());
            }
        }
    }

    fn copy(&self, text: String) {
        let copied = arboard::Clipboard::new().and_then(|mut c| c.set_text(text));
        self.ui.set_status(if copied.is_ok() { "복사했습니다." } else { "복사하지 못했습니다." }.into());
    }

    fn copy_transcript(&self) {
        self.copy(self.transcript_text(false));
    }

    /// 요약 앞에 제목과 일시를 붙여 복사한다. 다른 곳에 붙여 넣어도 어느 회의인지 알 수 있게.
    fn copy_summary(&self) {
        let Some((_, meta)) = self.records.iter().find(|(id, _)| *id == self.selected) else { return };
        self.copy(summary_clip(meta, &self.ui.get_summary()));
    }

    fn open_settings(&mut self) {
        self.ui.set_api_key(self.config.soniox_api_key.as_str().into());
        // 설정한 마이크가 지금 연결되어 있지 않아도 목록에 남겨, 저장할 때 지워지지 않게 한다.
        let mut mics = vec![String::new()];
        mics.extend(audio::input_names());
        if !mics.contains(&self.config.mic) {
            mics.push(self.config.mic.clone());
        }
        let current = mics.iter().position(|m| *m == self.config.mic).unwrap_or(0);
        let labels: Vec<SharedString> = mics
            .iter()
            .map(|m| if m.is_empty() { "시스템 기본".into() } else { m.as_str().into() })
            .collect();
        self.ui.set_mics(ModelRc::new(VecModel::from(labels)));
        self.ui.set_mic_index(current as i32);
        self.mics = mics;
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

    fn save_settings(&mut self, key: &str, mic: i32) {
        self.config.soniox_api_key = key.trim().to_string();
        if let Some(name) = usize::try_from(mic).ok().and_then(|i| self.mics.get(i)) {
            self.config.mic = name.clone();
        }
        match store::save_config(&self.config) {
            Ok(()) => {
                self.ui.set_settings_open(false);
                self.ui.set_status(SharedString::new());
            }
            Err(e) => {
                log::error("config_save_failed", json!({ "error": e.to_string() }));
                self.ui.set_status(format!("설정을 저장하지 못했습니다: {e}").into());
            }
        }
    }
}

fn main() -> Result<(), slint::PlatformError> {
    let launched = Instant::now();
    log::init();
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
    ui.on_toggle_pause(|| app(|a| a.toggle_pause()));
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
    ui.on_rename_record(|id, title| app(|a| a.rename_record(&id, &title)));
    ui.on_rename_speaker(|key, name| app(|a| a.rename_speaker(&key, &name)));
    ui.on_delete_record(|| app(|a| a.delete_selected()));
    ui.on_summarize(|| app(|a| a.summarize()));
    ui.on_copy_transcript(|| app(|a| a.copy_transcript()));
    ui.on_toggle_play(|| app(|a| a.toggle_play()));
    ui.on_seek(|secs| app(|a| a.seek((secs.max(0.0) * 1000.0) as u64)));
    ui.on_play_from(|ms| app(|a| a.play_from(ms.max(0) as u64)));
    ui.on_copy_summary(|| app(|a| a.copy_summary()));
    ui.on_open_settings(|| app(|a| a.open_settings()));
    ui.on_save_settings(|key, mic| app(|a| a.save_settings(&key, mic)));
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
    let levels = Rc::new(VecModel::from(vec![0.0; LEVEL_BARS]));
    ui.set_levels(ModelRc::from(levels.clone()));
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
        levels,
        ticks: 0,
        live: None,
        importing: HashSet::new(),
        summarizing: None,
        timer: Timer::default(),
        mics: Vec::new(),
        player: None,
        play_timer: Timer::default(),
    }));
    app(|a| a.show_records());

    // 개발용: 켜자마자 녹음을 시작하고 N초 뒤에 완료를 누른 것처럼 동작한다 (긴 녹음 시험).
    // RECOSORI_SELFTEST_SUMMARY 도 있으면 이어서 AI 요약까지 누른다.
    if let Some(secs) = std::env::var("RECOSORI_SELFTEST").ok().and_then(|s| s.parse().ok()) {
        Timer::single_shot(Duration::from_millis(300), || app(|a| a.toggle_record()));
        Timer::single_shot(Duration::from_secs(secs), || app(|a| a.toggle_record()));
        // RECOSORI_SELFTEST_PAUSE="12,20" 이면 12초에 일시정지하고 20초에 재개한다.
        if let Ok(pause) = std::env::var("RECOSORI_SELFTEST_PAUSE") {
            for at in pause.split(',').filter_map(|s| s.parse().ok()) {
                Timer::single_shot(Duration::from_secs(at), || app(|a| a.toggle_pause()));
            }
        }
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
        ui.set_lines(ModelRc::new(VecModel::from(vec![Line { time: "00:00".into(), start_ms: 0, text: "안녕하세요".into(), speaker: 0 }])));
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

        let center = |label: &str| {
            let e = i_slint_backend_testing::ElementHandle::find_by_accessible_label(&ui, label)
                .find(|e| e.absolute_position().x < 264.0)
                .unwrap_or_else(|| panic!("사이드바에 {label} 이 있어야 한다"));
            (e.absolute_position().x + e.size().width / 2.0, e.absolute_position().y + e.size().height / 2.0)
        };
        let (button, row, recorder) = (center("녹음 파일 가져오기…"), center("기록"), center("녹음 시작"));
        let places = [
            ("받아쓴 글 영역", 700.0, 500.0),
            ("사이드바 버튼", button.0, button.1),
            ("기록 목록의 행", row.0, row.1),
            ("녹음 컨트롤러", recorder.0, recorder.1 + 50.0),
        ];
        for (what, x, y) in places {
            send_mouse_click(&ui, 360.0, name_y);
            assert!(typed(&ui), "이름 칸을 다시 누르면 포커스가 들어와야 한다");
            send_mouse_click(&ui, x, y);
            assert!(!typed(&ui), "{what}을 누르면 포커스가 풀려야 한다");
        }

        send_mouse_click(&ui, 360.0, name_y);
        send_key(&ui, Key::Return);
        assert!(!typed(&ui), "Enter 를 누르면 포커스가 풀려야 한다");
    }

    /// 삭제 아이콘은 확인 창을 띄우고, 창에서 삭제를 골라야만 지운다.
    #[test]
    fn delete_asks_for_confirmation() {
        i_slint_backend_testing::init_no_event_loop();
        let ui = AppWindow::new().unwrap();
        ui.window().set_size(slint::LogicalSize::new(1080.0, 720.0));
        ui.set_selected_id("a".into());
        ui.set_record_title("기록".into());
        ui.show().unwrap();
        let deleted = Rc::new(Cell::new(0));
        ui.on_delete_record({
            let deleted = deleted.clone();
            move || deleted.set(deleted.get() + 1)
        });

        // 버튼의 정확한 위치는 글꼴에 따라 달라서, 있을 만한 범위를 훑으며 누른다.
        // 테스트 환경에서는 메뉴 막대가 창 안에 그려져 그만큼 아래로 밀린다.
        let scan = |xs: std::ops::Range<i32>, ys: std::ops::Range<i32>, done: &dyn Fn() -> bool| {
            for y in ys.step_by(6) {
                for x in xs.clone().step_by(6) {
                    send_mouse_click(&ui, x as f32, y as f32);
                    if done() {
                        return true;
                    }
                }
            }
            false
        };
        let open = || scan(1036..1064, 20..110, &|| ui.get_confirm_delete());

        assert!(open(), "머리글 오른쪽 끝의 삭제 아이콘을 누르면 확인 창이 떠야 한다");
        assert_eq!(deleted.get(), 0, "아이콘을 누른 것만으로는 지우지 않는다");
        send_mouse_click(&ui, 100.0, 600.0);
        assert!(ui.get_confirm_delete() && deleted.get() == 0, "창 밖을 눌러도 닫히거나 지워지지 않는다");

        // 창 아래쪽 버튼 줄을 왼쪽부터 훑으면 취소가 먼저 눌린다.
        assert!(scan(560..730, 380..480, &|| !ui.get_confirm_delete()), "취소를 누르면 창이 닫혀야 한다");
        assert_eq!(deleted.get(), 0, "취소하면 지우지 않는다");

        assert!(open());
        // 오른쪽부터 훑으면 삭제가 먼저 눌린다.
        let pressed_delete = (380..480).step_by(6).any(|y| {
            (560..730).rev().step_by(6).any(|x| {
                send_mouse_click(&ui, x as f32, y as f32);
                !ui.get_confirm_delete()
            })
        });
        assert!(pressed_delete && deleted.get() == 1, "삭제를 누르면 창이 닫히고 한 번 지워야 한다");
    }

    /// 마우스 없이 키보드만으로 버튼을 누르고 확인 창을 닫을 수 있어야 한다.
    #[test]
    fn keyboard_reaches_buttons_and_dialogs() {
        i_slint_backend_testing::init_no_event_loop();
        let ui = AppWindow::new().unwrap();
        ui.window().set_size(slint::LogicalSize::new(1080.0, 720.0));
        ui.set_selected_id("a".into());
        ui.set_record_title("기록".into());
        ui.show().unwrap();
        let count = |n: &Rc<Cell<i32>>| {
            let n = n.clone();
            move || n.set(n.get() + 1)
        };
        let (started, deleted) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
        ui.on_toggle_record(count(&started));
        ui.on_delete_record(count(&deleted));

        // 첫 Tab 은 사이드바의 녹음 버튼으로 간다.
        send_key(&ui, Key::Tab);
        send_key(&ui, " ");
        assert_eq!(started.get(), 1, "Tab 으로 간 녹음 버튼을 Space 로 누를 수 있어야 한다");

        ui.set_confirm_delete(true);
        send_key(&ui, Key::Escape);
        assert!(!ui.get_confirm_delete(), "Esc 로 확인 창이 닫혀야 한다");

        // 확인 창이 떠 있으면 Tab 은 창 안의 버튼만 돈다: 취소, 삭제.
        ui.set_confirm_delete(true);
        send_key(&ui, Key::Tab);
        send_key(&ui, " ");
        assert!(!ui.get_confirm_delete() && deleted.get() == 0, "첫 Tab 은 취소 버튼이다");
        assert_eq!(started.get(), 1, "창 뒤의 버튼은 눌리지 않는다");

        ui.set_confirm_delete(true);
        send_key(&ui, Key::Tab);
        send_key(&ui, Key::Tab);
        send_key(&ui, Key::Return);
        assert!(!ui.get_confirm_delete() && deleted.get() == 1, "둘째 Tab 은 삭제 버튼이다");

        // 창 안에서 Tab 을 계속 눌러도 뒤쪽으로 나가지 않는다.
        ui.set_confirm_delete(true);
        for _ in 0..7 {
            send_key(&ui, Key::Tab);
        }
        send_key(&ui, " ");
        assert_eq!(started.get(), 1, "Tab 이 창 밖으로 나가면 안 된다");
    }

    /// 원본이 있는 지난 기록에만 재생 막대가 보이고, 문단 시각을 누르면 그 자리부터 재생해야 한다.
    #[test]
    fn player_shows_only_with_audio_and_time_click_plays() {
        use i_slint_backend_testing::ElementHandle;
        i_slint_backend_testing::init_no_event_loop();
        let ui = AppWindow::new().unwrap();
        ui.window().set_size(slint::LogicalSize::new(1080.0, 720.0));
        ui.set_selected_id("a".into());
        ui.set_record_title("기록".into());
        let line = |time: &str, ms, text: &str| Line { time: time.into(), start_ms: ms, text: text.into(), speaker: -1 };
        ui.set_lines(ModelRc::new(VecModel::from(vec![line("00:00", 0, "첫 문단"), line("01:05", 65_000, "둘째 문단")])));
        ui.show().unwrap();
        let (played, toggled) = (Rc::new(Cell::new(-1)), Rc::new(Cell::new(0)));
        ui.on_play_from({
            let played = played.clone();
            move |ms| played.set(ms)
        });
        ui.on_toggle_play({
            let toggled = toggled.clone();
            move || toggled.set(toggled.get() + 1)
        });
        let count = |label: &str| ElementHandle::find_by_accessible_label(&ui, label).count();
        let click_time = |ui: &AppWindow| {
            let e = ElementHandle::find_by_accessible_label(ui, "01:05").next().expect("문단 시각");
            let (p, size) = (e.absolute_position(), e.size());
            send_mouse_click(ui, p.x + size.width / 2.0, p.y + size.height / 2.0);
        };

        assert_eq!(count("원본 재생"), 0, "원본이 없으면 재생 막대가 없어야 한다");
        click_time(&ui);
        assert_eq!(played.get(), -1, "원본이 없으면 시각을 눌러도 재생하지 않는다");

        ui.set_has_audio(true);
        ui.set_play_len(120.0);
        assert_eq!(count("원본 재생") + count("재생 위치"), 2, "원본이 있으면 재생 버튼과 위치 막대가 보여야 한다");
        click_time(&ui);
        assert_eq!(played.get(), 65_000, "문단 시각을 누르면 그 자리부터 재생한다");

        // 타임라인 가운데를 누르면 길이의 절반으로 옮긴다. ← 는 5초 앞으로.
        let sought = Rc::new(Cell::new(-1.0f32));
        ui.on_seek({
            let sought = sought.clone();
            move |secs| sought.set(secs)
        });
        let bar = ElementHandle::find_by_accessible_label(&ui, "재생 위치").next().unwrap();
        let (p, size) = (bar.absolute_position(), bar.size());
        send_mouse_click(&ui, p.x + size.width / 2.0, p.y + size.height / 2.0);
        assert!((sought.get() - 60.0).abs() < 1.0, "가운데를 누르면 60초 근처: {}", sought.get());
        ui.set_play_pos(60.0);
        send_key(&ui, Key::LeftArrow);
        assert_eq!(sought.get(), 55.0, "← 는 5초 앞으로");

        let play = ElementHandle::find_by_accessible_label(&ui, "원본 재생").next().unwrap();
        play.invoke_accessible_default_action();
        assert_eq!(toggled.get(), 1);
        ui.set_playing(true);
        assert_eq!(count("일시정지"), 1, "재생 중에는 일시정지 버튼이 된다");

        ui.set_viewing_live(true);
        assert_eq!(count("재생 위치"), 0, "녹음 중인 기록에는 재생 막대가 없다");

        // 화자 이름 칸은 한글 네 글자쯤의 너비다.
        ui.set_viewing_live(false);
        let speaker = Speaker { key: "1".into(), name: "화자 1".into(), share: "50%".into(), time: "01:00".into(), parts: ModelRc::default() };
        ui.set_speakers(ModelRc::new(VecModel::from(vec![speaker])));
        let name = ElementHandle::find_by_accessible_label(&ui, "화자 이름").next().expect("화자 이름 칸");
        assert!(name.size().width <= 60.0, "이름 칸이 좁아져야 한다: {}", name.size().width);
        let bar = ElementHandle::find_by_accessible_label(&ui, "재생 위치").next().unwrap();
        assert!(bar.absolute_position().x > name.absolute_position().x + name.size().width, "재생 위치 영역이 이름 칸을 덮으면 안 된다");
        // 발언 비중은 타임라인 오른쪽, 재생 버튼은 오른쪽 칸에 있다.
        let right_of_bar = bar.absolute_position().x + bar.size().width;
        let stat = ElementHandle::find_by_accessible_label(&ui, "50% · 01:00").next().expect("발언 비중");
        let gap = stat.absolute_position().x - right_of_bar;
        assert!((0.0..=12.0).contains(&gap), "발언 비중은 타임라인 바로 오른쪽에 있어야 한다: {gap}");
        assert!(stat.size().width <= 90.0, "비중 칸은 글자 폭만큼만: {}", stat.size().width);
        // 재생 버튼과 시각은 맨 윗줄 오른쪽 끝에 붙는다. 앞에서 재생 중으로 바꿔 두어 버튼 이름이 "일시정지" 다.
        let play = ElementHandle::find_by_accessible_label(&ui, "일시정지").next().unwrap();
        let time = ElementHandle::find_by_accessible_label(&ui, "00:00 / 00:00").next().expect("재생 시각");
        let right_end = stat.absolute_position().x + stat.size().width;
        assert!((time.absolute_position().x + time.size().width - right_end).abs() < 1.0, "재생 시각은 오른쪽 끝에 붙는다");
        assert!(play.absolute_position().x < time.absolute_position().x, "재생 버튼은 시각 앞에 있다");
    }

    /// AI 요약 영역의 왼쪽 경계를 끌면 너비가 바뀌고, 받아쓴 글 자리는 250px 이상 남아야 한다.
    #[test]
    fn summary_panel_resizes_by_dragging_left_border() {
        use i_slint_backend_testing::ElementHandle;
        i_slint_backend_testing::init_no_event_loop();
        let ui = AppWindow::new().unwrap();
        ui.window().set_size(slint::LogicalSize::new(1080.0, 720.0));
        ui.set_selected_id("a".into());
        ui.set_summary("요약".into());
        ui.show().unwrap();
        // "AI 요약" 은 머리글 버튼과 패널 제목 둘인데, 아래쪽이 패널 제목이다. 패널 왼쪽 끝은 제목보다 16px 왼쪽.
        let panel_left = |ui: &AppWindow| {
            let title = ElementHandle::find_by_accessible_label(ui, "AI 요약")
                .max_by(|a, b| a.absolute_position().y.total_cmp(&b.absolute_position().y))
                .unwrap();
            title.absolute_position().x - 16.0
        };
        let drag = |ui: &AppWindow, from: f32, to: f32| {
            let button = PointerEventButton::Left;
            let at = |x: f32| slint::LogicalPosition::new(x, 400.0);
            ui.window().dispatch_event(WindowEvent::PointerMoved { position: at(from) });
            ui.window().dispatch_event(WindowEvent::PointerPressed { position: at(from), button });
            for step in 1..=10 {
                ui.window().dispatch_event(WindowEvent::PointerMoved { position: at(from + (to - from) * step as f32 / 10.0) });
            }
            ui.window().dispatch_event(WindowEvent::PointerReleased { position: at(to), button });
        };

        let before = panel_left(&ui);
        drag(&ui, before + 2.0, before - 98.0);
        let after = panel_left(&ui);
        assert!((before - after - 100.0).abs() < 2.0, "왼쪽으로 100px 끌면 100px 넓어진다: {before} → {after}");

        drag(&ui, after + 2.0, 0.0);
        assert!(panel_left(&ui) - 264.0 >= 249.0, "아무리 끌어도 받아쓴 글 자리는 250px 남는다: {}", panel_left(&ui) - 264.0);

        ui.set_summary_width(0.0);
        assert!((panel_left(&ui) - before).abs() < 1.0, "0 이면 자동 너비로 돌아간다");
    }

    /// 설정 창에서 고른 마이크 번호가 저장으로 넘어가야 한다.
    #[test]
    fn settings_saves_chosen_mic() {
        use i_slint_backend_testing::ElementHandle;
        i_slint_backend_testing::init_no_event_loop();
        let ui = AppWindow::new().unwrap();
        ui.window().set_size(slint::LogicalSize::new(1080.0, 720.0));
        ui.set_mics(ModelRc::new(VecModel::from(vec![SharedString::from("시스템 기본"), "MacBook Pro 마이크".into(), "외장 마이크".into()])));
        ui.set_mic_index(1);
        ui.set_settings_open(true);
        ui.show().unwrap();
        let saved = Rc::new(Cell::new(-1));
        ui.on_save_settings({
            let saved = saved.clone();
            move |_, mic| saved.set(mic)
        });

        // 마이크 목록이 맨 위라서 첫 Tab 으로 간다. 아래 화살표로 다음 마이크를 고른다.
        send_key(&ui, Key::Tab);
        send_key(&ui, Key::DownArrow);
        assert_eq!(ui.get_mic_index(), 2, "키보드로 마이크를 바꿀 수 있어야 한다");

        let save = ElementHandle::find_by_accessible_label(&ui, "저장").next().expect("저장 버튼");
        let (p, size) = (save.absolute_position(), save.size());
        send_mouse_click(&ui, p.x + size.width / 2.0, p.y + size.height / 2.0);
        assert_eq!(saved.get(), 2, "고른 마이크 번호가 저장으로 넘어가야 한다");
    }

    /// 그림만 있는 버튼도 화면 낭독기가 읽을 이름이 있고, 좁은 창에서도 받아쓴 글 자리가 남아야 한다.
    #[test]
    fn buttons_are_named_and_narrow_window_keeps_transcript() {
        use i_slint_backend_testing::ElementHandle;
        i_slint_backend_testing::init_no_event_loop();
        let ui = AppWindow::new().unwrap();
        ui.window().set_size(slint::LogicalSize::new(760.0, 480.0));
        ui.set_selected_id("a".into());
        ui.set_summary("요약".into());
        ui.set_recording(true);
        ui.show().unwrap();

        for name in ["일시정지", "녹음 완료", "녹음 파일 가져오기…", "받아쓴 글 복사", "기록 삭제", "설정"] {
            assert_eq!(ElementHandle::find_by_accessible_label(&ui, name).count(), 1, "{name} 버튼에 이름이 있어야 한다");
        }

        // 요약 복사 버튼은 요약 패널 오른쪽 위에 있다. 패널 왼쪽 끝은 그보다 패널 너비만큼 왼쪽이다.
        let copy = ElementHandle::find_by_accessible_label(&ui, "요약 복사").next().unwrap();
        let panel_right = copy.absolute_position().x + copy.size().width + 12.0;
        assert!((panel_right - 760.0).abs() < 1.0, "요약 패널은 창 안에 있어야 한다: {panel_right}");
        let transcript_copy = ElementHandle::find_by_accessible_label(&ui, "받아쓴 글 복사").next().unwrap();
        assert!(transcript_copy.absolute_position().x < 760.0, "머리글 버튼이 창 밖으로 밀리면 안 된다");
        // "AI 요약" 은 머리글 버튼과 요약 패널 제목 둘인데, 아래쪽이 패널 제목이다.
        let title = ElementHandle::find_by_accessible_label(&ui, "AI 요약")
            .max_by(|a, b| a.absolute_position().y.total_cmp(&b.absolute_position().y));
        let panel_left = title.expect("요약 패널 제목").absolute_position().x - 16.0;
        assert!(panel_left - 264.0 >= 250.0, "좁은 창에서도 받아쓴 글 너비가 250 이상이어야 한다: {}", panel_left - 264.0);
    }

    /// 녹음 컨트롤러는 꺾이지 않고 움직인다: 녹음을 끝내면 바닥은 그대로 둔 채 줄어들고,
    /// 빈 화면으로 갈 때는 가운데까지 곧은 대각선으로 간다.
    #[test]
    fn recorder_moves_in_one_motion() {
        use i_slint_backend_testing::{ElementHandle, mock_elapsed_time};
        i_slint_backend_testing::init_no_event_loop();
        let ui = AppWindow::new().unwrap();
        ui.window().set_size(slint::LogicalSize::new(1080.0, 720.0));
        ui.set_selected_id("a".into());
        ui.set_recording(true);
        ui.show().unwrap();
        let dock = ElementHandle::find_by_element_id(&ui, "AppWindow::dock").next().expect("녹음 컨트롤러");
        // (왼쪽, 위, 아래)
        let frame = |ms: u64| {
            mock_elapsed_time(std::time::Duration::from_millis(ms));
            let (p, s) = (dock.absolute_position(), dock.size());
            (p.x, p.y, p.y + s.height)
        };
        frame(1000);

        ui.set_recording(false);
        let stop: Vec<_> = [0, 80, 80, 80, 400].map(frame).into();
        assert!(stop[4].1 > stop[0].1 + 20.0, "녹음을 끝내면 카드가 낮아져야 한다: {stop:?}");
        for f in &stop {
            assert!((f.2 - stop[0].2).abs() < 0.5, "줄어드는 동안 바닥은 제자리여야 한다: {stop:?}");
        }
        assert!(stop[1].1 > stop[0].1 && stop[2].1 > stop[1].1 && stop[3].1 > stop[2].1, "처음부터 끝까지 고르게 줄어야 한다: {stop:?}");

        ui.set_selected_id("".into());
        let go: Vec<_> = [0, 80, 80, 80, 400].map(frame).into();
        let (dx, dy) = (go[4].0 - go[0].0, go[4].1 - go[0].1);
        assert!(dx > 300.0 && dy < -100.0, "가운데로 가야 한다: {go:?}");
        for f in &go[1..4] {
            let (px, py) = ((f.0 - go[0].0) / dx, (f.1 - go[0].1) / dy);
            assert!(px > 0.0 && px < 1.0 && (px - py).abs() < 0.02, "가로와 세로가 같은 비율로 움직여야 대각선이다: {go:?}");
        }
    }

    /// 목록의 행은 한 번 눌러 선택되고, 더 보기(…) 버튼이나 오른쪽 클릭 메뉴로 이름을 바꾸거나 지운다.
    #[test]
    fn sidebar_row_menu_renames_and_deletes() {
        use i_slint_backend_testing::{ElementHandle, mock_elapsed_time};
        i_slint_backend_testing::init_no_event_loop();
        let ui = AppWindow::new().unwrap();
        ui.window().set_size(slint::LogicalSize::new(1080.0, 720.0));
        let item = |id: &str, title: &str, live| RecordItem { id: id.into(), title: title.into(), live, ..Default::default() };
        let records = vec![item("a", "첫째", false), item("b", "둘째", false), item("c", "셋째", true)];
        ui.set_records(ModelRc::new(VecModel::from(records)));
        ui.set_selected_id("a".into());
        ui.show().unwrap();
        ui.on_select({
            let ui = ui.as_weak();
            move |id| ui.unwrap().set_selected_id(id)
        });
        let deleted = Rc::new(Cell::new(0));
        ui.on_delete_record({
            let deleted = deleted.clone();
            move || deleted.set(deleted.get() + 1)
        });
        let renamed = Rc::new(RefCell::new(Vec::new()));
        ui.on_rename_record({
            let renamed = renamed.clone();
            move |id, title| renamed.borrow_mut().push((id.to_string(), title.to_string()))
        });
        let tick = || mock_elapsed_time(std::time::Duration::from_millis(600));
        let row = |title: &str| {
            let e = ElementHandle::find_by_accessible_label(&ui, title).find(|e| e.size().height > 50.0).expect("행");
            (e.absolute_position(), e.size())
        };
        // 실제 마우스처럼 먼저 올려 두고 누른다.
        let click = |x: f32, y: f32, button: PointerEventButton| {
            let position = slint::LogicalPosition::new(x, y);
            ui.window().dispatch_event(WindowEvent::PointerMoved { position });
            ui.window().dispatch_event(WindowEvent::PointerMoved { position });
            ui.window().dispatch_event(WindowEvent::PointerPressed { position, button });
            ui.window().dispatch_event(WindowEvent::PointerReleased { position, button });
            tick();
        };
        // 메뉴는 누른 자리에 뜬다. 항목의 위치는 메뉴 안에서의 위치로 나오므로 뜬 자리를 더한다.
        let menu_at = Cell::new((0.0, 0.0));
        let open_more = |title: &str| {
            let (p, s) = row(title);
            click(p.x + s.width - 23.0, p.y + s.height / 2.0, PointerEventButton::Left);
            menu_at.set((p.x + s.width - 38.0, p.y + s.height / 2.0 + 15.0));
        };
        let open_context = |title: &str| {
            let (p, _) = row(title);
            click(p.x + 40.0, p.y + 27.0, PointerEventButton::Right);
            menu_at.set((p.x + 40.0, p.y + 27.0));
        };
        let choose = |label: &str| {
            let e = ElementHandle::find_by_accessible_label(&ui, label).next().unwrap_or_else(|| panic!("메뉴에 {label} 이 있어야 한다"));
            let (p, s, at) = (e.absolute_position(), e.size(), menu_at.get());
            click(at.0 + p.x + s.width / 2.0, at.1 + p.y + s.height / 2.0, PointerEventButton::Left);
        };

        let (p, _) = row("둘째");
        click(p.x + 40.0, p.y + 27.0, PointerEventButton::Left);
        assert_eq!(ui.get_selected_id(), "b", "행을 한 번 누르면 선택돼야 한다");
        click(p.x + 40.0, p.y - 27.0, PointerEventButton::Left);
        assert_eq!(ui.get_selected_id(), "a", "다른 행도 한 번에 선택돼야 한다");

        // 더 보기 → 이름 변경: 이름 칸이 열리고, 고쳐 쓰고 Enter 를 누르면 저장을 부른다.
        open_more("둘째");
        choose("이름 변경");
        assert_eq!(ui.get_editing_id(), "b");
        assert_eq!(ui.get_selected_id(), "a", "이름을 바꾼다고 선택이 바뀌지는 않는다");
        send_key(&ui, "새");
        send_key(&ui, Key::Return);
        tick();
        assert_eq!(ui.get_editing_id(), "", "Enter 로 이름 칸이 닫힌다");
        assert_eq!(*renamed.borrow(), [("b".to_string(), "새".to_string())], "원래 이름을 지우고 새 이름으로 저장한다");

        // Esc 는 저장하지 않는다.
        open_more("둘째");
        choose("이름 변경");
        send_key(&ui, "버림");
        send_key(&ui, Key::Escape);
        tick();
        assert_eq!(ui.get_editing_id(), "");
        assert_eq!(renamed.borrow().len(), 1, "Esc 로 닫으면 저장하지 않는다");

        // 오른쪽 클릭 → 삭제: 그 기록을 고른 뒤 확인 창을 띄운다.
        open_context("둘째");
        choose("삭제");
        assert_eq!(ui.get_selected_id(), "b", "삭제를 고른 기록이 선택된다");
        assert!(ui.get_confirm_delete(), "확인 창이 떠야 한다");
        assert_eq!(deleted.get(), 0, "확인 전에는 지우지 않는다");
        send_key(&ui, Key::Escape);
        assert!(!ui.get_confirm_delete());

        // 녹음 중인 기록은 삭제가 꺼져 있다.
        open_more("셋째");
        choose("삭제");
        assert!(!ui.get_confirm_delete(), "녹음 중인 기록은 지울 수 없다");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delete_selects_the_record_below() {
        let records: Vec<(String, Meta)> = ["c", "b", "a"].iter().map(|id| (id.to_string(), Meta::default())).collect();
        assert_eq!(next_after_delete(&records, "c").as_deref(), Some("b"), "맨 위를 지우면 그 아래");
        assert_eq!(next_after_delete(&records, "b").as_deref(), Some("a"), "가운데를 지우면 그 아래");
        assert_eq!(next_after_delete(&records, "a"), None, "맨 아래를 지우면 빈 화면");
        assert_eq!(next_after_delete(&records[..1], "c"), None, "하나뿐이면 빈 화면");
    }

    #[test]
    fn summary_copy_starts_with_title_and_time() {
        let created = Local.with_ymd_and_hms(2026, 12, 18, 11, 4, 0).unwrap().timestamp();
        let meta = Meta { title: "주간 회의".into(), created, duration_secs: 8276, ..Meta::default() };
        assert_eq!(summary_clip(&meta, "■ 결정 사항\n- 배포는 금요일\n"), "주간 회의\n2026-12-18 11:04 · 2:17:56\n\n■ 결정 사항\n- 배포는 금요일");
    }
}
