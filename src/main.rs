mod audio;
mod store;
mod stt;
mod summary;

use std::cell::{Cell, RefCell};
use std::fs::File;
use std::io::Write;
use std::rc::Rc;
use std::time::{Duration, Instant};

use chrono::{Local, TimeZone};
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
    /// 확정된 글만 이어 쓴다. 앱이 죽어도 여기까지는 남는다.
    file: File,
    /// 지금 문단에서 확정된 글.
    cur: String,
    /// 모델의 마지막 행이 지금 문단인지.
    open: bool,
    time: SharedString,
    /// 녹음 완료를 누른 시점의 길이(초).
    duration: Option<u64>,
    heard: bool,
    warned: bool,
}

impl Live {
    fn on_tokens(&mut self, finals: Vec<String>, pending: &str) {
        for token in finals {
            match token.as_str() {
                "<end>" => self.end_paragraph(),
                "<fin>" => {}
                text => {
                    let text = if self.cur.is_empty() { text.trim_start() } else { text }.replace('\n', " ");
                    if text.is_empty() {
                        continue;
                    }
                    if self.cur.is_empty() {
                        self.open_row();
                        let _ = write!(self.file, "[{}] ", self.time);
                    }
                    let _ = self.file.write_all(text.as_bytes());
                    self.cur.push_str(&text);
                    if self.cur.len() > LONG_PARAGRAPH && text.ends_with(['.', '?', '!']) {
                        self.end_paragraph();
                    }
                }
            }
        }

        let pending = if self.cur.is_empty() { pending.trim_start() } else { pending };
        if self.cur.is_empty() && pending.is_empty() {
            if self.open {
                self.model.remove(self.model.row_count() - 1);
                self.open = false;
            }
            return;
        }
        self.open_row();
        self.set_last_row(format!("{}{pending}", self.cur));
    }

    fn open_row(&mut self) {
        if !self.open {
            self.time = clock(self.started.elapsed().as_secs()).into();
            self.model.push(Line { time: self.time.clone(), text: SharedString::new() });
            self.open = true;
        }
    }

    fn set_last_row(&self, text: String) {
        self.model.set_row_data(self.model.row_count() - 1, Line { time: self.time.clone(), text: text.into() });
    }

    fn end_paragraph(&mut self) {
        if !self.cur.is_empty() {
            let _ = self.file.write_all(b"\n");
            let text = std::mem::take(&mut self.cur);
            self.set_last_row(text);
            self.open = false;
        }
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
    live: Option<Live>,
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
                let lines = store::read_lines(id).into_iter().map(|(time, text)| Line { time: time.into(), text: text.into() });
                Rc::new(VecModel::from(lines.collect::<Vec<_>>()))
            }
        };
        let is_live = live.is_some();
        self.ui.set_selected_id(id.into());
        self.ui.set_record_title(meta.title.as_str().into());
        self.show_meta(&meta);
        self.ui.set_lines(ModelRc::from(self.lines.clone()));
        self.ui.set_viewing_live(is_live);
        self.ui.set_summary(store::read_summary(id).into());
        self.ui.set_summarizing(self.summarizing.as_deref() == Some(id));
        self.ui.set_status(SharedString::new());
        if is_live {
            self.ui.invoke_follow_live();
        } else {
            self.ui.invoke_to_top();
        }
    }

    fn api_key(&self) -> String {
        if self.config.soniox_api_key.is_empty() {
            std::env::var("SONIOX_API_KEY").unwrap_or_default()
        } else {
            self.config.soniox_api_key.clone()
        }
    }

    fn toggle_record(&mut self) {
        if self.live.is_some() { self.stop_recording() } else { self.start_recording() }
    }

    fn start_recording(&mut self) {
        let key = self.api_key();
        if key.is_empty() {
            self.open_settings();
            self.ui.set_status("녹음하려면 설정에 Soniox API 키를 먼저 입력해 주세요.".into());
            return;
        }
        let (tx, rx) = tokio::sync::mpsc::channel(audio::BUFFER_CHUNKS);
        let mic = match audio::Mic::start(tx) {
            Ok(mic) => mic,
            Err(e) => return self.ui.set_status(e.into()),
        };
        let now = Local::now();
        let id = now.format("%Y%m%d-%H%M%S").to_string();
        let meta = Meta { title: now.format("%m월 %d일 %H:%M 녹음").to_string(), created: now.timestamp(), duration_secs: 0 };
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
            cur: String::new(),
            open: false,
            time: SharedString::new(),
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
    }

    fn on_stt(&mut self, id: &str, event: stt::Event) {
        let Some(live) = self.live.as_mut().filter(|l| l.id == id) else { return };
        match event {
            stt::Event::Tokens { finals, pending } => live.on_tokens(finals, &pending),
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
            }
        }
        self.ui.set_recording(false);
        self.ui.set_finishing(false);
        self.ui.set_level(0.0);
        self.ui.set_status(error.unwrap_or_default().into());
        self.show_records();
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
        if id.is_empty() || self.is_live(&id) {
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
        let transcript: String = self.lines.iter().map(|l| format!("[{}] {}\n", l.time, l.text)).collect();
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
        self.copy(self.lines.iter().map(|l| l.text.to_string()).collect::<Vec<_>>().join("\n"));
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
    ui.on_select(|id| app(|a| a.select(&id)));
    ui.on_rename(|title| app(|a| a.rename(&title)));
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
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("tokio runtime");
    APP.set(Some(App {
        ui,
        rt,
        config: store::load_config(),
        records: store::list(),
        records_model,
        selected: String::new(),
        lines: Rc::new(VecModel::default()),
        live: None,
        summarizing: None,
        timer: Timer::default(),
    }));
    app(|a| a.show_records());

    // 개발용: 켜자마자 녹음을 시작하고 N초 뒤에 완료를 누른 것처럼 동작한다 (긴 녹음 시험).
    // RECOSORI_SELFTEST_SUMMARY 도 있으면 이어서 AI 요약까지 누른다.
    if let Some(secs) = std::env::var("RECOSORI_SELFTEST").ok().and_then(|s| s.parse().ok()) {
        Timer::single_shot(Duration::from_millis(300), || app(|a| a.toggle_record()));
        Timer::single_shot(Duration::from_secs(secs), || app(|a| a.toggle_record()));
        if std::env::var_os("RECOSORI_SELFTEST_SUMMARY").is_some() {
            Timer::single_shot(Duration::from_secs(secs + 2), || app(|a| a.summarize()));
        }
    }

    let window = app(|a| a.ui.clone_strong());
    window.run()?;

    // 녹음 중에 창을 닫아도 기록은 남긴다.
    app(|a| a.finish(None));
    Ok(())
}
