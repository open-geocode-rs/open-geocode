use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use open_geocode::{
    alloc,
    builder::{BuildPlan, Leftover, plan_build},
    resources,
};
use ratatui::{
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    text::Line,
};

use crate::{
    ask::{Asker, PastedRow, Question, Reply},
    batch::{BatchFile, BatchSession, Run},
    engine::{self, Answer, Engine},
    format,
    home::{self, BuildRecord, Estimate, Home, PackInfo},
    job::{self, BuildInput, BuildJob, BuildOptions, BuildRequest, Built},
    net,
    regions::{self, Region},
    ui,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Screen {
    Home,
    Region,
    Confirm,
    Build,
    Done,
    Query,
    Json,
    BatchSetup,
    BatchRun,
    BatchDone,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Search,
    Reverse,
    Batch,
}

impl Mode {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Search => "search",
            Self::Reverse => "reverse",
            Self::Batch => "batch",
        }
    }

    fn next(self) -> Self {
        match self {
            Self::Search => Self::Reverse,
            Self::Reverse => Self::Batch,
            Self::Batch => Self::Search,
        }
    }
}

pub(crate) const DONE_ITEMS: [&str; 3] = ["Open query shell", "Serve now", "Quit"];
pub(crate) const REGION_ROWS: usize = 13;
pub(crate) const SERVE_ADDRESS: &str = "127.0.0.1:8080";

pub(crate) struct RegionRow {
    pub region: &'static Region,
    pub positions: Vec<usize>,
    pub trail: Option<String>,
}

#[derive(Default)]
pub(crate) enum Live {
    #[default]
    Checking,
    Checked {
        remote: Result<net::Remote, String>,
        data_at: Option<i64>,
    },
}

pub(crate) enum BuildView {
    Idle,
    Running {
        job: BuildJob,
        printed: usize,
        warned: usize,
    },
    Built(Built),
    Failed(String),
}

impl BuildView {
    pub(crate) fn running(job: BuildJob) -> Self {
        Self::Running {
            job,
            printed: 0,
            warned: 0,
        }
    }

    pub(crate) fn job(&self) -> Option<&BuildJob> {
        match self {
            Self::Running { job, .. } => Some(job),
            Self::Idle | Self::Built(_) | Self::Failed(_) => None,
        }
    }

    pub(crate) fn built(&self) -> Option<&Built> {
        match self {
            Self::Built(built) => Some(built),
            Self::Idle | Self::Running { .. } | Self::Failed(_) => None,
        }
    }
}

struct Active {
    name: String,
    dir: PathBuf,
    engine: Arc<Engine>,
    asker: Asker,
}

pub(crate) struct OnDisk {
    pub path: PathBuf,
    pub bytes: u64,
    pub data_at: Option<i64>,
}

pub(crate) struct App {
    pub screen: Screen,
    pub quit: bool,
    pub scrollback: Vec<Line<'static>>,
    pub flow_lines: usize,
    pub erase: Option<usize>,
    pub farewell: Vec<String>,
    pub serve: Option<PathBuf>,
    pub flash: Option<(String, Instant)>,
    pub started: Instant,
    pub width: u16,
    pub home: Arc<Home>,
    pub home_cursor: usize,
    pub packs: Vec<PackInfo>,
    pub updates: Arc<Mutex<HashMap<PathBuf, i64>>>,
    pub history: Vec<BuildRecord>,
    active: Option<Active>,
    pub region_query: String,
    pub region_cursor: usize,
    pub region_scroll: usize,
    pub region_path: Vec<usize>,
    pub region: &'static Region,
    pub picked: Vec<usize>,
    pub pack_name: String,
    pub force_download: bool,
    pub on_disk: Option<OnDisk>,
    pub live: Arc<Mutex<Live>>,
    pub plan: Option<Result<BuildPlan, String>>,
    pub force: bool,
    pub openaddresses: bool,
    pub confirm_cursor: usize,
    pub build: BuildView,
    pub show_logs: bool,
    pub heap: Option<u64>,
    pub free_disk: Option<u64>,
    sampled: Instant,
    pub done_cursor: usize,
    pub query: String,
    pub mode: Mode,
    pub answer: Option<Result<Answer, String>>,
    pub reading: Vec<(String, &'static str)>,
    pub hit_cursor: usize,
    pub json_scroll: usize,
    pub json_all: bool,
    pub batch_text: String,
    batch_dirty: bool,
    pub batch_rows: Vec<PastedRow>,
    pub batch_note: String,
    pub batch_millis: f64,
    pub batch: Option<BatchSession>,
    preview_for: Option<Vec<bool>>,
    pub batch_button: usize,
    pub batch_candidate: Option<BatchFile>,
    pub batch_choice: usize,
    pub batch_error: Option<String>,
    clipboard: Option<arboard::Clipboard>,
    pub stopping_builds: Vec<BuildJob>,
    pub stopping_runs: Vec<Run>,
}

impl App {
    pub(crate) fn new(home: Home) -> Self {
        let home = Arc::new(home);
        let packs = home.packs();
        let history = home.history();
        let region = packs
            .first()
            .and_then(|pack| pack.regions.first().copied())
            .unwrap_or_else(|| regions::tree().root());
        let app = Self {
            screen: Screen::Home,
            quit: false,
            scrollback: ui::logo(),
            flow_lines: 0,
            erase: None,
            farewell: Vec::new(),
            serve: None,
            flash: None,
            started: Instant::now(),
            width: 96,
            home,
            home_cursor: 0,
            packs,
            updates: Arc::new(Mutex::new(HashMap::new())),
            history,
            active: None,
            region_query: String::new(),
            region_cursor: 0,
            picked: Vec::new(),
            pack_name: String::new(),
            region_scroll: 0,
            region_path: Vec::new(),
            region,
            force_download: false,
            on_disk: None,
            live: Arc::new(Mutex::new(Live::default())),
            plan: None,
            force: false,
            openaddresses: false,
            confirm_cursor: 0,
            build: BuildView::Idle,
            show_logs: false,
            heap: None,
            free_disk: None,
            sampled: Instant::now(),
            done_cursor: 0,
            query: String::new(),
            mode: Mode::Search,
            answer: None,
            reading: Vec::new(),
            hit_cursor: 0,
            json_scroll: 0,
            json_all: false,
            batch_text: String::new(),
            batch_dirty: false,
            batch_rows: Vec::new(),
            batch_note: String::new(),
            batch_millis: 0.0,
            batch: None,
            preview_for: None,
            batch_button: 0,
            batch_candidate: None,
            batch_choice: 0,
            batch_error: None,
            clipboard: None,
            stopping_builds: Vec::new(),
            stopping_runs: Vec::new(),
        };
        app.check_updates();
        app
    }

    fn check_updates(&self) {
        for pack in &self.packs {
            let urls: Vec<String> = pack
                .regions
                .iter()
                .filter_map(|region| region.geofabrik_state_url())
                .collect();
            if urls.is_empty() {
                continue;
            }
            let (updates, dir) = (Arc::clone(&self.updates), pack.dir.clone());
            thread::spawn(move || {
                if let Some(at) = urls
                    .iter()
                    .filter_map(|url| net::state_timestamp(url).ok())
                    .max()
                {
                    updates.lock().expect("updates lock").insert(dir, at);
                }
            });
        }
    }

    pub(crate) fn update_for(&self, pack: &PackInfo) -> Option<i64> {
        let newest = *self.updates.lock().expect("updates lock").get(&pack.dir)?;
        (newest > pack.data_at?).then_some(newest)
    }

    pub(crate) fn pack_dir(&self) -> PathBuf {
        let regions = self.build_regions();
        match regions.as_slice() {
            [region] => self.home.pack_dir(region),
            _ if !self.pack_name.trim().is_empty() => {
                self.home.named_pack_dir(self.pack_name.trim())
            }
            many => self.home.named_pack_dir(
                &many
                    .iter()
                    .map(|region| region.slug())
                    .collect::<Vec<_>>()
                    .join("-"),
            ),
        }
    }

    pub(crate) fn build_inputs(&self) -> Vec<BuildInput> {
        self.build_regions()
            .into_iter()
            .map(|region| BuildInput::of(&self.home, region, self.force_download))
            .collect()
    }

    pub(crate) fn downloads(&self) -> bool {
        self.force_download || self.on_disk.is_none()
    }

    pub(crate) fn imported_rows(&self) -> u64 {
        self.openaddresses_data()
            .filter(|_| self.openaddresses)
            .map_or(0, |data| data.rows)
    }

    pub(crate) fn openaddresses_data(&self) -> Option<regions::OpenAddresses> {
        self.build_regions()
            .iter()
            .filter_map(|region| region.openaddresses)
            .reduce(|total, data| regions::OpenAddresses {
                rows: total.rows + data.rows,
                bytes: total.bytes + data.bytes,
            })
    }

    pub(crate) fn download_bytes(&self) -> u64 {
        match &*self.live.lock().expect("live lock") {
            Live::Checked {
                remote: Ok(remote), ..
            } => remote.bytes,
            Live::Checking | Live::Checked { remote: Err(_), .. } => None,
        }
        .unwrap_or(self.region.osm.bytes)
    }

    pub(crate) fn input_bytes(&self) -> u64 {
        let regions = self.build_regions();
        if regions.len() > 1 {
            return regions.iter().map(|region| region.osm.bytes).sum();
        }
        match (&self.on_disk, self.downloads()) {
            (Some(extract), false) => extract.bytes,
            _ => self.download_bytes(),
        }
    }

    pub(crate) fn estimate(&self) -> Option<Estimate> {
        home::estimate(
            &self.history,
            self.input_bytes(),
            self.openaddresses && self.openaddresses_data().is_some(),
        )
    }

    pub(crate) fn estimate_for(&self, region: &Region) -> Option<Estimate> {
        home::estimate(&self.history, region.osm.bytes, false)
    }

    fn replan(&mut self) {
        let pack = self.pack_dir();
        self.plan = Some(
            plan_build(
                self.input_bytes(),
                self.imported_rows(),
                &pack,
                &pack,
                None,
                None,
                true,
            )
            .map_err(|error| format!("{error:#}")),
        );
    }

    pub(crate) fn shortfalls(&self) -> Vec<String> {
        let Some(Ok(plan)) = &self.plan else {
            return Vec::new();
        };
        let mut shortfalls = plan.shortfalls.clone();
        if self.downloads() {
            let extract = self.home.extract_path(self.region);
            let (what, mut needed) = ("the download", self.download_bytes());
            let what = if resources::same_volume(&extract, &self.pack_dir()) {
                needed += plan.scratch_disk_needed_bytes + plan.output_disk_needed_bytes;
                "the download and the build"
            } else {
                what
            };
            if let Some(free) = resources::free_disk(&extract)
                && needed > free
            {
                let dir = extract.parent().unwrap_or(&extract);
                shortfalls.push(format!(
                    "disk at {}: {what} need about {}, {} free",
                    dir.display(),
                    format::bytes(needed),
                    format::bytes(free)
                ));
            }
        }
        shortfalls
    }

    pub(crate) fn can_build(&self) -> bool {
        matches!(self.plan, Some(Ok(_))) && (self.force || self.shortfalls().is_empty())
    }

    pub(crate) fn command(&self) -> String {
        let mut command = format!("og build --region {}", self.region.id);
        if self.force_download {
            command.push_str(" --download");
        }
        if self.force {
            command.push_str(" --force");
        }
        if self.openaddresses && self.openaddresses_data().is_some() {
            command.push_str(" --openaddresses");
        }
        command
    }

    pub(crate) fn region_here(&self) -> &'static Region {
        let tree = regions::tree();
        self.region_path
            .last()
            .map_or_else(|| tree.root(), |index| tree.at(*index))
    }

    pub(crate) fn region_rows(&self) -> Vec<RegionRow> {
        let tree = regions::tree();
        if self.region_browsing() {
            let here = self.region_here();
            let mut rows = vec![RegionRow {
                region: here,
                positions: Vec::new(),
                trail: None,
            }];
            rows.extend(here.children.iter().map(|index| RegionRow {
                region: tree.at(*index),
                positions: Vec::new(),
                trail: None,
            }));
            return rows;
        }
        let mut matches: Vec<(RegionRow, i64)> = tree
            .searchable()
            .filter_map(|region| {
                let trail = tree.trail(region);
                let (positions, score) =
                    find(&self.region_query, &region.name, &trail).or_else(|| {
                        region
                            .aliases
                            .iter()
                            .filter_map(|alias| find(&self.region_query, alias, &trail))
                            .map(|(_, score)| (Vec::new(), score - 500_000))
                            .max_by_key(|(_, score)| *score)
                    })?;
                let row = RegionRow {
                    region,
                    positions,
                    trail: Some(trail),
                };
                Some((row, score))
            })
            .collect();
        matches.sort_by_key(|(_, score)| std::cmp::Reverse(*score));
        matches.into_iter().map(|(row, _)| row).collect()
    }

    pub(crate) fn region_browsing(&self) -> bool {
        self.region_query.trim().is_empty()
    }

    pub(crate) fn region_capacity(&self) -> usize {
        if self.region_browsing() && self.region_scroll == 0 {
            REGION_ROWS - 1
        } else {
            REGION_ROWS
        }
    }

    pub(crate) fn build_regions(&self) -> Vec<&'static Region> {
        let tree = regions::tree();
        if self.picked.is_empty() {
            return vec![self.region];
        }
        self.picked.iter().map(|index| tree.at(*index)).collect()
    }

    pub(crate) fn is_picked(&self, region: &Region) -> bool {
        self.picked.contains(&region.index)
    }

    pub(crate) fn toggle_picked(&mut self) -> Option<String> {
        let tree = regions::tree();
        let region = self
            .region_rows()
            .get(self.region_cursor)
            .map(|row| row.region)?;
        let index = region.index;
        if let Some(at) = self.picked.iter().position(|picked| *picked == index) {
            self.picked.remove(at);
            return None;
        }
        let overlapping: Vec<usize> = self
            .picked
            .iter()
            .copied()
            .filter(|picked| regions::overlaps(tree, region, tree.at(*picked)))
            .collect();
        self.picked.retain(|picked| !overlapping.contains(picked));
        self.picked.push(index);
        self.region = region;
        match overlapping.as_slice() {
            [] => None,
            picked => {
                let names = picked
                    .iter()
                    .map(|index| tree.at(*index).name.clone())
                    .collect::<Vec<_>>()
                    .join(", ");
                Some(format!(
                    "{} covers {names}, so {names} came off the list.",
                    region.name
                ))
            }
        }
    }

    fn region_follow(&mut self) {
        if self.region_cursor < self.region_scroll {
            self.region_scroll = self.region_cursor;
        } else if self.region_cursor >= self.region_scroll + self.region_capacity() {
            self.region_scroll = (self.region_cursor + 1).saturating_sub(REGION_ROWS).max(1);
        }
    }

    fn region_reset(&mut self, cursor: usize) {
        self.region_cursor = cursor;
        self.region_scroll = 0;
        self.region_follow();
    }

    fn region_open(&mut self, region: &'static Region) {
        self.region_path = regions::tree().ancestors(region);
        self.region_path.push(region.index);
        self.region_query.clear();
        self.region_reset(0);
    }

    fn region_up(&mut self) {
        let Some(left) = self.region_path.pop() else {
            return;
        };
        let cursor = self
            .region_rows()
            .iter()
            .position(|row| row.region.index == left)
            .unwrap_or(0);
        self.region_reset(cursor);
    }

    fn region_select(&mut self, region: &'static Region) {
        self.region = region;
        self.picked.clear();
        self.pack_name.clear();
        self.region_query.clear();
        self.region_path = regions::tree().ancestors(region);
        let cursor = self
            .region_rows()
            .iter()
            .position(|row| row.region.index == region.index)
            .unwrap_or(0);
        self.region_reset(cursor);
        self.force_download = false;
        self.open_confirm();
    }

    fn open_confirm(&mut self) {
        self.on_disk = self.home.extract(self.region).map(|extract| OnDisk {
            data_at: open_geocode::builder::replication_timestamp(&extract.path)
                .ok()
                .flatten(),
            path: extract.path,
            bytes: extract.bytes,
        });
        let live = Arc::new(Mutex::new(Live::default()));
        self.live = Arc::clone(&live);
        let region = self.region;
        thread::spawn(move || {
            let remote = net::head(&region.osm.url);
            let data_at = region
                .geofabrik_state_url()
                .map(|url| net::state_timestamp(&url));
            *live.lock().expect("live lock") = Live::Checked {
                remote: remote.map_err(|error| format!("{error:#}")),
                data_at: data_at.and_then(Result::ok),
            };
        });
        self.force = false;
        self.replan();
        self.confirm_cursor = 0;
        self.screen = Screen::Confirm;
    }

    pub(crate) fn flash_text(&self) -> Option<&str> {
        self.flash
            .as_ref()
            .filter(|(_, at)| at.elapsed() < Duration::from_secs(4))
            .map(|(text, _)| text.as_str())
    }

    fn flash(&mut self, text: impl Into<String>) {
        self.flash = Some((text.into(), Instant::now()));
    }

    fn push_flow(&mut self, lines: Vec<Line<'static>>) {
        self.flow_lines += lines.len();
        self.scrollback.extend(lines);
    }

    fn erase_flow(&mut self) {
        if self.flow_lines > 0 {
            self.erase = Some(self.flow_lines);
            self.flow_lines = 0;
        }
    }

    pub(crate) fn tick(&mut self) {
        if self.build.job().is_some() && self.sampled.elapsed() >= Duration::from_secs(1) {
            self.heap = alloc::live_bytes().map(|bytes| bytes as u64);
            self.free_disk = resources::free_disk(&self.pack_dir());
            self.sampled = Instant::now();
        }
        self.finish_stopping();
        self.tick_build();
        self.tick_batch();
        if self.batch_dirty {
            self.refresh_batch();
        }
        self.take_reply();
    }

    fn finish_stopping(&mut self) {
        let builds = self
            .stopping_builds
            .extract_if(.., |job| job.background.is_finished())
            .map(|mut job| job.background.stop());
        let runs = self
            .stopping_runs
            .extract_if(.., |run| run.background.is_finished())
            .map(|mut run| run.background.stop());
        let stopped = builds.chain(runs).collect::<Vec<_>>();
        for error in stopped.into_iter().filter_map(Result::err) {
            self.flash(format!("{error:#}"));
        }
    }

    fn tick_build(&mut self) {
        let BuildView::Running {
            job,
            printed,
            warned,
        } = &mut self.build
        else {
            return;
        };
        let inner = usize::from(ui::content_width(self.width));
        let mut lines = Vec::new();
        {
            let warnings = job.progress.warnings.lock().expect("warnings lock");
            for warning in &warnings[*warned..] {
                lines.extend(ui::warning_line(warning, inner));
            }
            *warned = warnings.len();
        }
        {
            let steps = job.progress.steps.lock().expect("steps lock");
            while let Some(step) = steps.get(*printed).filter(|step| step.secs.is_some()) {
                lines.extend(ui::step_done(step, inner));
                *printed += 1;
            }
        }
        let outcome = job.background.take();
        self.push_flow(lines);
        let Some(outcome) = outcome else {
            return;
        };
        match outcome {
            Ok(built) => {
                self.history = self.home.history();
                self.packs = self.home.packs();
                self.check_updates();
                self.build = BuildView::Built(built);
                self.done_cursor = 0;
                self.screen = Screen::Done;
            }
            Err(error) if job::cancelled(&error) => self.build = BuildView::Idle,
            Err(error) => self.build = BuildView::Failed(format!("{error:#}")),
        }
    }

    fn tick_batch(&mut self) {
        let Some(session) = &mut self.batch else {
            return;
        };
        let Some(run) = &mut session.run else {
            return;
        };
        let Some(outcome) = run.background.take() else {
            return;
        };
        match outcome {
            Ok(()) => {
                session.summarize();
                session.run = None;
                self.batch_button = 0;
                self.screen = Screen::BatchDone;
            }
            Err(error) if job::cancelled(&error) => session.run = None,
            Err(error) => {
                session.run = None;
                self.batch_error = Some(format!("{error:#}"));
            }
        }
    }

    fn take_reply(&mut self) {
        let Some(reply) = self.active.as_mut().and_then(|active| active.asker.take()) else {
            return;
        };
        match reply {
            Reply::Search { answer, reading } => {
                self.reading = reading;
                self.show_answer(answer);
            }
            Reply::Reverse(answer) => {
                self.reading.clear();
                self.show_answer(answer);
            }
            Reply::Pasted { rows, note } => {
                self.batch_millis = rows
                    .iter()
                    .filter_map(|row| row.answer.as_ref())
                    .map(|answer| answer.millis)
                    .sum();
                self.batch_rows = rows;
                self.batch_note = note;
                self.hit_cursor = self.hit_cursor.min(self.batch_rows.len().saturating_sub(1));
            }
            Reply::Addresses(hits) => {
                if let (Some(session), Some(used)) = (&mut self.batch, self.preview_for.take()) {
                    session.previews.insert(used, hits);
                }
            }
        }
    }

    fn show_answer(&mut self, answer: Result<Answer, String>) {
        self.hit_cursor = 0;
        self.answer = Some(answer);
    }

    pub(crate) fn answer(&self) -> Option<&Answer> {
        self.answer.as_ref()?.as_ref().ok()
    }

    pub(crate) fn asking(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| active.asker.busy())
    }

    pub(crate) fn active_name(&self) -> &str {
        self.active
            .as_ref()
            .map_or("", |active| active.name.as_str())
    }

    pub(crate) fn records(&self) -> u64 {
        self.active
            .as_ref()
            .map_or(0, |active| active.engine.records())
    }

    pub(crate) fn on_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            if let Some(job) = self.build.job() {
                job.background.cancel();
            }
            self.farewell.push("Cancelled.".to_string());
            self.quit = true;
            return;
        }
        match self.screen {
            Screen::Home => self.home_key(key),
            Screen::Region => self.region_key(key),
            Screen::Confirm => self.confirm_key(key),
            Screen::Build => self.build_key(key),
            Screen::Done => self.done_key(key),
            Screen::Query => self.query_key(key),
            Screen::Json => self.json_key(key),
            Screen::BatchSetup => self.batch_setup_key(key),
            Screen::BatchRun => self.batch_run_key(key),
            Screen::BatchDone => self.batch_done_key(key),
        }
    }

    fn home_key(&mut self, key: KeyEvent) {
        let rows = self.packs.len() + 1;
        let on_build = self.home_cursor == self.packs.len();
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.home_cursor = wrap_back(self.home_cursor, rows);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.home_cursor = wrap_forward(self.home_cursor, rows);
            }
            KeyCode::Char('b') => self.screen = Screen::Region,
            KeyCode::Enter if on_build => self.screen = Screen::Region,
            KeyCode::Enter => {
                let dir = self.packs[self.home_cursor].dir.clone();
                if self.activate(&dir) {
                    self.open_query(Mode::Search);
                }
            }
            KeyCode::Char('v') if !on_build => {
                self.serve = Some(self.packs[self.home_cursor].dir.clone());
                self.quit = true;
            }
            KeyCode::Char('g') if !on_build => {
                let dir = self.packs[self.home_cursor].dir.clone();
                if self.activate(&dir) {
                    self.open_query(Mode::Batch);
                }
            }
            KeyCode::Char('u') if !on_build => {
                let pack = &self.packs[self.home_cursor];
                let covered = pack.regions.clone();
                let pack_name = pack.name.clone();
                if let (Some((first, rest)), Some(_)) =
                    (covered.split_first(), self.update_for(pack))
                {
                    self.region = first;
                    self.region_path = regions::tree().ancestors(first);
                    self.picked = if rest.is_empty() {
                        Vec::new()
                    } else {
                        covered.iter().map(|region| region.index).collect()
                    };
                    self.pack_name = if rest.is_empty() {
                        String::new()
                    } else {
                        pack_name
                    };
                    self.force_download = true;
                    self.open_confirm();
                } else {
                    let name = pack.name.clone();
                    self.flash(format!("{name} has the newest data its publisher has."));
                }
            }
            KeyCode::Esc | KeyCode::Char('q') => self.quit = true,
            _ => {}
        }
    }

    fn activate(&mut self, dir: &Path) -> bool {
        if self.active.as_ref().is_some_and(|active| active.dir == dir) {
            return true;
        }
        match Engine::open(dir) {
            Ok(engine) => {
                let engine = Arc::new(engine);
                self.active = Some(Active {
                    name: self
                        .packs
                        .iter()
                        .find(|pack| pack.dir == dir)
                        .map_or_else(|| dir.display().to_string(), |pack| pack.name.clone()),
                    dir: dir.to_path_buf(),
                    asker: Asker::new(Arc::clone(&engine)),
                    engine,
                });
                self.batch_dirty = true;
                true
            }
            Err(error) => {
                self.flash(format!("{error:#}"));
                false
            }
        }
    }

    fn region_key(&mut self, key: KeyEvent) {
        let rows = self.region_rows();
        let count = rows.len().max(1);
        match key.code {
            KeyCode::Up => {
                self.region_cursor = wrap_back(self.region_cursor, count);
                self.region_follow();
            }
            KeyCode::Down => {
                self.region_cursor = wrap_forward(self.region_cursor, count);
                self.region_follow();
            }
            KeyCode::PageUp => {
                self.region_cursor = self.region_cursor.saturating_sub(REGION_ROWS);
                self.region_follow();
            }
            KeyCode::PageDown => {
                self.region_cursor = (self.region_cursor + REGION_ROWS).min(count - 1);
                self.region_follow();
            }
            KeyCode::Char(' ') => {
                if let Some(displaced) = self.toggle_picked() {
                    self.flash(displaced);
                }
            }
            KeyCode::Enter => {
                if !self.picked.is_empty() {
                    self.region_query.clear();
                    self.open_confirm();
                    return;
                }
                let Some(row) = rows.get(self.region_cursor) else {
                    return;
                };
                let all = self.region_browsing() && self.region_cursor == 0;
                if !all && !row.region.children.is_empty() {
                    self.region_open(row.region);
                } else {
                    self.region_select(row.region);
                }
            }
            KeyCode::Right => {
                let all = self.region_browsing() && self.region_cursor == 0;
                if let Some(row) = rows.get(self.region_cursor)
                    && !all
                    && !row.region.children.is_empty()
                {
                    self.region_open(row.region);
                }
            }
            KeyCode::Left if self.region_browsing() => self.region_up(),
            KeyCode::Esc => {
                if !self.region_browsing() {
                    self.region_query.clear();
                    self.region_reset(0);
                } else if self.region_path.is_empty() {
                    self.picked.clear();
                    self.pack_name.clear();
                    self.screen = Screen::Home;
                } else {
                    self.region_up();
                }
            }
            KeyCode::Backspace => {
                if self.region_query.pop().is_some() {
                    self.region_reset(0);
                } else {
                    self.region_up();
                }
            }
            KeyCode::Char(c) => {
                self.region_query.push(c);
                self.region_reset(0);
            }
            _ => {}
        }
    }

    fn confirm_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Left | KeyCode::Right | KeyCode::Tab => self.confirm_cursor ^= 1,
            KeyCode::Char('d') if self.on_disk.is_some() => {
                self.force_download ^= true;
                self.replan();
            }
            KeyCode::Char('f') => self.force ^= true,
            KeyCode::Char('o') if self.openaddresses_data().is_some() => {
                self.openaddresses ^= true;
                self.replan();
            }
            KeyCode::Enter if self.confirm_cursor == 1 => self.screen = Screen::Region,
            KeyCode::Enter if !self.can_build() => {
                self.flash(
                    "Too little memory or disk for this build: free some, or f to build anyway.",
                );
            }
            KeyCode::Enter => self.start_build(),
            KeyCode::Esc => self.screen = Screen::Region,
            _ => {}
        }
    }

    fn start_build(&mut self) {
        let pack = self.pack_dir();
        let inputs = self.build_inputs();

        if self.stopping_builds.iter().any(|job| {
            inputs
                .iter()
                .any(|input| job.touches(&pack, &input.extract))
        }) {
            self.flash(format!(
                "The last build of {} is still stopping; start again in a moment.",
                self.region.name
            ));
            return;
        }
        let mut lines = ui::choices(self);
        lines.extend(ui::build_header(self));
        self.push_flow(lines);
        self.heap = alloc::live_bytes().map(|bytes| bytes as u64);
        self.free_disk = resources::free_disk(&pack);
        self.build = BuildView::running(BuildJob::start(
            BuildRequest {
                inputs,
                pack,
                options: BuildOptions {
                    force: self.force,
                    leftover: Leftover::Resume,
                    openaddresses: self.openaddresses && self.openaddresses_data().is_some(),
                    ..BuildOptions::default()
                },
            },
            Arc::clone(&self.home),
        ));
        self.show_logs = false;
        self.screen = Screen::Build;
    }

    fn build_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('l') => self.show_logs ^= true,
            KeyCode::Esc => {
                if let BuildView::Running { job, .. } =
                    std::mem::replace(&mut self.build, BuildView::Idle)
                {
                    job.background.cancel();
                    self.stopping_builds.push(job);
                }
                self.erase_flow();
                self.open_confirm();
            }
            _ => {}
        }
    }

    fn done_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Left => {
                self.done_cursor = wrap_back(self.done_cursor, DONE_ITEMS.len());
            }
            KeyCode::Right | KeyCode::Tab => {
                self.done_cursor = wrap_forward(self.done_cursor, DONE_ITEMS.len());
            }
            KeyCode::Enter => match self.done_cursor {
                0 => {
                    let dir = self.pack_dir();
                    self.erase_flow();
                    if self.active.as_ref().is_some_and(|active| active.dir == dir) {
                        self.active = None;
                    }
                    if self.activate(&dir) {
                        self.open_query(Mode::Search);
                    }
                }
                1 => {
                    self.scrollback.extend(ui::done_summary(self));
                    self.serve = Some(self.pack_dir());
                    self.quit = true;
                }
                _ => {
                    self.scrollback.extend(ui::done_summary(self));
                    self.quit = true;
                }
            },
            KeyCode::Esc | KeyCode::Char('q') => {
                self.scrollback.extend(ui::done_summary(self));
                self.quit = true;
            }
            _ => {}
        }
    }

    fn open_query(&mut self, mode: Mode) {
        self.query.clear();
        self.clear_answer();
        self.set_mode(mode);
        self.screen = Screen::Query;
    }

    fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
        if mode == Mode::Batch {
            self.batch_dirty = true;
        } else {
            self.refresh_query();
        }
    }

    fn refresh_query(&mut self) {
        let Some(Active { asker, .. }) = &mut self.active else {
            return;
        };
        let question = match self.mode {
            Mode::Search if !self.query.trim().is_empty() => {
                Some(Question::Search(self.query.clone()))
            }
            Mode::Reverse => {
                engine::point(&self.query).map(|(lat, lon)| Question::Reverse { lat, lon })
            }
            Mode::Search | Mode::Batch => None,
        };
        if let Some(question) = question {
            asker.ask(question);
        } else {
            asker.forget();
            self.clear_answer();
        }
    }

    fn clear_answer(&mut self) {
        self.answer = None;
        self.reading.clear();
        self.hit_cursor = 0;
    }

    fn open_json(&mut self) {
        self.json_scroll = 0;
        self.json_all = false;
        self.screen = Screen::Json;
    }

    pub(crate) fn hits(&self) -> &[engine::Hit] {
        self.answer().map_or(&[], |answer| answer.hits.as_slice())
    }

    fn query_key(&mut self, key: KeyEvent) {
        if self.mode == Mode::Batch {
            self.batch_key(key);
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let hits = self.hits().len();
        match key.code {
            KeyCode::Char('r') if ctrl => {
                self.query.clear();
                self.set_mode(if self.mode == Mode::Reverse {
                    Mode::Search
                } else {
                    Mode::Reverse
                });
            }
            KeyCode::Tab => self.set_mode(self.mode.next()),
            KeyCode::Up if hits > 0 => self.hit_cursor = wrap_back(self.hit_cursor, hits),
            KeyCode::Down if hits > 0 => self.hit_cursor = wrap_forward(self.hit_cursor, hits),
            KeyCode::Enter if hits > 0 => self.open_json(),
            KeyCode::Esc => {
                if self.query.is_empty() {
                    self.screen = Screen::Home;
                } else {
                    self.query.clear();
                    self.refresh_query();
                }
            }
            KeyCode::Backspace => {
                self.query.pop();
                self.refresh_query();
            }
            KeyCode::Char(c) if !ctrl => {
                self.query.push(c);
                self.refresh_query();
            }
            _ => {}
        }
    }

    fn batch_key(&mut self, key: KeyEvent) {
        if self.batch_candidate.is_some() {
            match key.code {
                KeyCode::Left | KeyCode::Right => {
                    self.batch_choice ^= 1;
                    return;
                }
                KeyCode::Enter if self.batch_choice == 0 => {
                    if let Some(file) = self.batch_candidate.take() {
                        self.open_batch_setup(file);
                    }
                    return;
                }
                KeyCode::Enter | KeyCode::Esc => {
                    self.drop_batch_file();
                    return;
                }
                _ => {}
            }
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let rows = self.batch_rows.len();
        match key.code {
            KeyCode::Tab => self.set_mode(self.mode.next()),
            KeyCode::Char('r') if ctrl => {
                self.query.clear();
                self.set_mode(Mode::Reverse);
            }
            KeyCode::Char('u') if ctrl => self.edit_batch(String::clear),
            KeyCode::Char('g') if ctrl => {
                if self
                    .batch_rows
                    .get(self.hit_cursor)
                    .is_some_and(|row| row.hit().is_some())
                {
                    self.open_json();
                } else {
                    self.flash("That row has no match to show.");
                }
            }
            KeyCode::Char('j') if ctrl => self.edit_batch(|text| text.push('\n')),
            KeyCode::Enter => self.edit_batch(|text| text.push('\n')),
            KeyCode::Up if rows > 0 => self.hit_cursor = wrap_back(self.hit_cursor, rows),
            KeyCode::Down if rows > 0 => self.hit_cursor = wrap_forward(self.hit_cursor, rows),
            KeyCode::Esc => {
                if self.batch_text.is_empty() {
                    self.screen = Screen::Home;
                } else {
                    self.edit_batch(String::clear);
                }
            }
            KeyCode::Backspace => self.edit_batch(|text| {
                text.pop();
            }),
            KeyCode::Char(c) if !ctrl => self.edit_batch(|text| text.push(c)),
            _ => {}
        }
    }

    fn edit_batch(&mut self, edit: impl FnOnce(&mut String)) {
        edit(&mut self.batch_text);
        self.batch_dirty = true;
    }

    fn drop_batch_file(&mut self) {
        self.batch_candidate = None;
        self.batch_choice = 0;
        self.edit_batch(String::clear);
    }

    fn refresh_batch(&mut self) {
        self.batch_dirty = false;
        let typed = self.batch_text.trim().trim_matches('"');
        if !typed.is_empty() && !typed.contains('\n') {
            let path = Path::new(typed);
            if self
                .batch_candidate
                .as_ref()
                .is_some_and(|file| file.path == path)
            {
                return;
            }
            if let Some(file) = BatchFile::from_path(path) {
                self.batch_candidate = Some(file);
                self.batch_choice = 0;
                self.batch_rows.clear();
                self.batch_note.clear();
                if let Some(active) = &mut self.active {
                    active.asker.forget();
                }
                return;
            }
        }
        self.batch_candidate = None;
        let Some(Active { asker, .. }) = &mut self.active else {
            return;
        };
        if self.batch_text.trim().is_empty() {
            asker.forget();
            self.batch_rows.clear();
            self.batch_note.clear();
            self.batch_millis = 0.0;
            self.hit_cursor = 0;
        } else {
            asker.ask(Question::Pasted(self.batch_text.clone()));
        }
    }

    pub(crate) fn on_paste(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        match self.screen {
            Screen::Query if self.mode == Mode::Batch => {
                self.edit_batch(|batch| batch.push_str(&text));
            }
            Screen::Query => {
                self.query
                    .push_str(text.lines().next().unwrap_or("").trim());
                self.refresh_query();
            }
            Screen::Region => {
                self.region_query
                    .push_str(text.lines().next().unwrap_or("").trim());
                self.region_reset(0);
            }
            _ => {}
        }
    }

    fn open_batch_setup(&mut self, file: BatchFile) {
        self.batch = Some(BatchSession::new(file));
        self.batch_error = None;
        self.screen = Screen::BatchSetup;
        self.ask_preview();
    }

    fn ask_preview(&mut self) {
        let (Some(session), Some(Active { asker, .. })) = (&self.batch, &mut self.active) else {
            return;
        };
        if session.previews.contains_key(&session.used) {
            return;
        }
        let addresses = session
            .file
            .sample()
            .iter()
            .map(|row| session.query(row))
            .collect();
        asker.ask(Question::Addresses(addresses));
        self.preview_for = Some(session.used.clone());
    }

    fn batch_setup_key(&mut self, key: KeyEvent) {
        let Some(session) = &mut self.batch else {
            self.screen = Screen::Query;
            return;
        };
        let columns = session.used.len().max(1);
        match key.code {
            KeyCode::Left => session.column = wrap_back(session.column, columns),
            KeyCode::Right | KeyCode::Tab => session.column = wrap_forward(session.column, columns),
            KeyCode::Char(' ') | KeyCode::Up | KeyCode::Down => {
                if let Some(on) = session.used.get_mut(session.column) {
                    *on ^= true;
                }
                self.ask_preview();
            }
            KeyCode::Enter if !session.has_address() => {
                self.flash("Pick at least one column for the address.");
            }
            KeyCode::Enter => self.start_batch_run(),
            KeyCode::Esc => {
                self.batch_candidate = self.batch.take().map(|session| session.file);
                self.batch_choice = 0;
                self.screen = Screen::Query;
            }
            _ => {}
        }
    }

    fn start_batch_run(&mut self) {
        let (Some(session), Some(active)) = (&mut self.batch, &self.active) else {
            return;
        };
        self.batch_error = None;
        session.start(&active.dir);
        let lines = ui::batch_header(self);
        self.push_flow(lines);
        self.screen = Screen::BatchRun;
    }

    fn batch_run_key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Esc {
            if let Some(session) = &mut self.batch
                && let Some(run) = session.run.take()
            {
                run.background.cancel();
                self.stopping_runs.push(run);
            }
            self.batch_error = None;
            self.erase_flow();
            self.screen = Screen::BatchSetup;
        }
    }

    fn batch_done_key(&mut self, key: KeyEvent) {
        let buttons = 2;
        match key.code {
            KeyCode::Left => self.batch_button = wrap_back(self.batch_button, buttons),
            KeyCode::Right | KeyCode::Tab => {
                self.batch_button = wrap_forward(self.batch_button, buttons);
            }
            KeyCode::Enter => {
                if self.batch_button == 0 {
                    self.erase_flow();
                    self.open_query(Mode::Search);
                } else {
                    self.erase_flow();
                    self.screen = Screen::Home;
                }
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                self.erase_flow();
                self.screen = Screen::Home;
            }
            _ => {}
        }
    }

    pub(crate) fn json_text(&self) -> String {
        if self.mode == Mode::Batch {
            return self
                .batch_rows
                .get(self.hit_cursor)
                .and_then(|row| row.answer.as_ref())
                .map(|answer| answer.collection.json(None))
                .unwrap_or_default();
        }
        let only = (!self.json_all).then_some(self.hit_cursor);
        self.answer()
            .map(|answer| answer.collection.json(only))
            .unwrap_or_default()
    }

    fn json_key(&mut self, key: KeyEvent) {
        let last = ui::json_lines(self).len().saturating_sub(ui::JSON_ROWS);
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.json_scroll = self.json_scroll.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.json_scroll = (self.json_scroll + 1).min(last);
            }
            KeyCode::PageUp => self.json_scroll = self.json_scroll.saturating_sub(10),
            KeyCode::PageDown | KeyCode::Char(' ') => {
                self.json_scroll = (self.json_scroll + 10).min(last);
            }
            KeyCode::Char('a') if self.mode != Mode::Batch => {
                self.json_all ^= true;
                self.json_scroll = 0;
            }
            KeyCode::Char('y') => self.copy_json(),
            KeyCode::Esc | KeyCode::Char('q') => self.screen = Screen::Query,
            _ => {}
        }
    }

    fn copy_json(&mut self) {
        let text = self.json_text();
        let lines = text.lines().count();
        if self.clipboard.is_none() {
            match arboard::Clipboard::new() {
                Ok(board) => self.clipboard = Some(board),
                Err(error) => {
                    self.flash(format!("Could not copy: {error}"));
                    return;
                }
            }
        }
        let Some(board) = &mut self.clipboard else {
            return;
        };
        match board.set_text(text) {
            Ok(()) => self.flash(format!("Copied {lines} lines of GeoJSON.")),
            Err(error) => self.flash(format!("Could not copy: {error}")),
        }
    }
}

fn find(query: &str, name: &str, trail: &str) -> Option<(Vec<usize>, i64)> {
    let (lower, origins): (Vec<char>, Vec<usize>) = name
        .chars()
        .enumerate()
        .flat_map(|(at, c)| c.to_lowercase().map(move |lower| (lower, at)))
        .unzip();
    let trail = trail.to_lowercase();
    let mut positions = Vec::new();
    let mut score = 0;
    for word in query.to_lowercase().split_whitespace() {
        let word: Vec<char> = word.chars().collect();
        if let Some((at, word_start)) = locate(&lower, &word) {
            score += if word_start { 100 } else { 40 };
            if at == 0 {
                score += 50;
            }
            positions.extend(&origins[at..at + word.len()]);
        } else if trail.contains(&word.iter().collect::<String>()) {
            score += 10;
        } else {
            return None;
        }
    }
    positions.sort_unstable();
    positions.dedup();
    Some((positions, score * 1_000 - name.chars().count() as i64))
}

fn locate(text: &[char], needle: &[char]) -> Option<(usize, bool)> {
    let at = |start: usize| text[start..].starts_with(needle);
    let word_start = |start: usize| start == 0 || !text[start - 1].is_alphanumeric();
    (0..text.len())
        .find(|&start| at(start) && word_start(start))
        .map(|start| (start, true))
        .or_else(|| {
            (0..text.len())
                .find(|&start| at(start))
                .map(|start| (start, false))
        })
}

fn wrap_back(index: usize, count: usize) -> usize {
    (index + count - 1) % count
}

fn wrap_forward(index: usize, count: usize) -> usize {
    (index + 1) % count
}

#[cfg(test)]
mod tests {
    use crate::test_support::TempDir;

    use super::*;

    fn stop_and_wait(app: &mut App) {
        app.on_key(KeyCode::Esc.into());
        while !app.stopping_builds.is_empty() || !app.stopping_runs.is_empty() {
            app.tick();
            std::thread::yield_now();
        }
    }

    #[test]
    fn stopping_a_build_that_already_failed_says_why() {
        let dir = TempDir::new("og-stop-build");
        let home = Home {
            root: dir.join("home"),
        };
        let mut app = App::new(Home {
            root: home.root.clone(),
        });
        let extract = dir.join("missing.osm.pbf");
        let job = BuildJob::start(
            BuildRequest {
                inputs: vec![BuildInput {
                    region: regions::tree().get("monaco").expect("Monaco"),
                    extract: extract.clone(),
                    download: false,
                }],
                pack: dir.join("pack"),
                options: BuildOptions::default(),
            },
            Arc::new(home),
        );
        while !job.background.is_finished() {
            std::thread::yield_now();
        }
        app.build = BuildView::running(job);
        app.screen = Screen::Build;

        stop_and_wait(&mut app);

        assert_eq!(
            app.flash_text(),
            Some(
                format!(
                    "the build failed before it stopped: input {} does not exist",
                    extract.display()
                )
                .as_str()
            )
        );
    }

    #[test]
    fn stopping_a_batch_run_that_already_failed_says_why() {
        let dir = TempDir::new("og-stop-batch");
        let input = dir.join("in.csv");
        std::fs::write(&input, "address\n1 Main St\n").expect("write the input");
        let mut app = App::new(Home {
            root: dir.join("home"),
        });
        let mut session = BatchSession::new(BatchFile::from_path(&input).expect("a batch file"));
        session.used = vec![false, true];
        session.start(&dir.join("pack"));
        while !session
            .run
            .as_ref()
            .expect("a run")
            .background
            .is_finished()
        {
            std::thread::yield_now();
        }
        app.batch = Some(session);
        app.screen = Screen::BatchRun;

        stop_and_wait(&mut app);

        assert_eq!(
            app.flash_text(),
            Some(
                format!(
                    "the run failed before it stopped: {} has no column at place 1",
                    input.display()
                )
                .as_str()
            )
        );
    }

    #[test]
    fn highlights_the_chars_of_the_name_that_matched() {
        let (positions, _) = find("stan", "İstanbul", "").expect("a match");
        assert_eq!(positions, [1, 2, 3, 4]);
        let name: Vec<char> = "İstanbul".chars().collect();
        assert_eq!(
            positions.iter().map(|at| name[*at]).collect::<String>(),
            "stan"
        );
    }
}
