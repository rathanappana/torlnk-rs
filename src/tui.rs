//! The terminal UI: a sidebar of categories plus Downloads and Seeding, a
//! search bar, and one list on the right. Engine calls and searches run as
//! tasks; the loop redraws a few times a second from fresh snapshots.

use crate::config::{self, Config};
use crate::engine::{Engine, HistoryItem, Item, State};
use crate::sources::{self, Answer, Group, Source, TorrentResult};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, List, ListItem, ListState, Paragraph};
use ratatui::{DefaultTerminal, Frame};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

const ACCENT: Color = Color::Rgb(0xa7, 0x8b, 0xfa);
const TEXT: Color = Color::Rgb(0xe9, 0xe4, 0xf5);
const DIM: Color = Color::Rgb(0x6b, 0x65, 0x77);
const GOOD: Color = Color::Rgb(0x86, 0xd6, 0xa2);
const WARN: Color = Color::Rgb(0xf0, 0xc5, 0x60);
const BAD: Color = Color::Rgb(0xee, 0x7d, 0x92);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Category(Option<Group>),
    Downloads,
    Seeding,
}

const SECTIONS: [(Section, &str); 7] = [
    (Section::Category(None), "All"),
    (Section::Category(Some(Group::Games)), "Games"),
    (Section::Category(Some(Group::Movies)), "Movies"),
    (Section::Category(Some(Group::Tv)), "TV"),
    (Section::Category(Some(Group::Anime)), "Anime"),
    (Section::Downloads, "Downloads"),
    (Section::Seeding, "Seeding"),
];

const HELP: &[(&str, &[(&str, &str)])] = &[
    (
        "Navigate",
        &[
            ("↑↓ / jk", "Move"),
            ("tab ←→", "Switch pane"),
            ("↵", "Open / search"),
            ("o", "Default download folder"),
            ("q", "Quit"),
        ],
    ),
    (
        "Search",
        &[
            ("/", "Edit search"),
            ("␣", "Mark for batch"),
            ("d", "Download (D: to folder)"),
            ("z", "Hide dead torrents"),
            ("y", "Copy magnet"),
            ("m", "Paste magnet or .torrent"),
        ],
    ),
    (
        "Downloads",
        &[
            ("p", "Pause/resume"),
            ("c", "Cancel, or remove from list (C: clear list)"),
        ],
    ),
    (
        "Seeding",
        &[("p", "Pause/resume"), ("c", "Stop seeding (files stay)")],
    ),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Sidebar,
    Search,
    Content,
}

enum PromptKind {
    DefaultFolder,
    DownloadTo(Vec<String>),
    Magnet,
}

struct Prompt {
    kind: PromptKind,
    text: String,
}

/// A row of the Downloads or Seeding list.
enum Row {
    Live(Item),
    Pending(String),
    Recent(HistoryItem),
}

/// What a key asks of the engine. The loop runs it, so key handling and drawing need no engine.
enum Cmd {
    /// Magnets or .torrent paths; a folder of None means the default one.
    Add(Vec<String>, Option<PathBuf>),
    PauseOrResume(Item),
    Cancel(Item),
    Forget(HistoryItem),
    ClearHistory,
}

struct App {
    cfg: Config,
    section: usize,
    focus: Focus,
    query: String,
    searched: Option<(String, usize)>,
    results: Vec<TorrentResult>,
    status: Vec<(Source, Option<Result<usize, String>>)>,
    answers: Option<mpsc::UnboundedReceiver<Answer>>,
    marked: HashSet<String>,
    hide_dead: bool,
    list: ListState,
    items: Vec<Item>,
    history: Vec<HistoryItem>,
    pending: Vec<String>,
    prompt: Option<Prompt>,
    help: bool,
    notice: String,
    notices: (mpsc::UnboundedSender<Note>, mpsc::UnboundedReceiver<Note>),
    quit: bool,
    /// Set by the folder prompt; the loop restarts the engine there, so no action can reach a stopped one.
    restart_to: Option<PathBuf>,
    /// The folder the running engine was started with.
    engine_dir: PathBuf,
}

/// What a background task reports back to the loop.
enum Note {
    Text(String),
    Added(String),
}

pub async fn run(engine: Engine, cfg: Config, add: Option<String>) -> std::io::Result<()> {
    let mut engine = Arc::new(engine);
    let mut app = App::new(cfg);
    if let Some(a) = add {
        app.apply(&engine, Cmd::Add(vec![a], None));
        app.section = 5;
        app.focus = Focus::Content;
    }
    let mut term = ratatui::init();
    let out = app.run(&mut term, &mut engine).await;
    ratatui::restore();
    engine.stop().await;
    out
}

impl App {
    fn new(cfg: Config) -> Self {
        Self {
            engine_dir: cfg.download_dir.clone(),
            cfg,
            section: 0,
            focus: Focus::Search,
            query: String::new(),
            searched: None,
            results: vec![],
            status: vec![],
            answers: None,
            marked: HashSet::new(),
            hide_dead: false,
            list: ListState::default(),
            items: vec![],
            history: vec![],
            pending: vec![],
            prompt: None,
            help: false,
            notice: String::new(),
            notices: mpsc::unbounded_channel(),
            quit: false,
            restart_to: None,
        }
    }

    async fn run(
        &mut self,
        term: &mut DefaultTerminal,
        engine: &mut Arc<Engine>,
    ) -> std::io::Result<()> {
        while !self.quit {
            self.items = engine.items();
            self.history = engine.history();
            self.tick();
            term.draw(|f| self.draw(f))?;
            // Blocking read, off the async workers; 250 ms keeps progress live.
            let ev = tokio::task::block_in_place(|| {
                event::poll(Duration::from_millis(250))?
                    .then(event::read)
                    .transpose()
            })?;
            if let Some(Event::Key(k)) = ev
                && k.kind != KeyEventKind::Release
                && let Some(cmd) = self.key(k)
            {
                self.apply(engine, cmd);
            }
            if let Some(dir) = self.restart_to.take() {
                self.notice = "Moving the default folder…".into();
                term.draw(|f| self.draw(f))?;
                engine.stop().await;
                *engine = match Engine::start(dir.clone()).await {
                    Ok(e) => {
                        self.notice = format!("Downloads now go to {}", dir.display());
                        Arc::new(e)
                    }
                    // The old folder worked a moment ago; go back to it rather than run engineless.
                    Err(e) => {
                        self.notice = format!("✗ could not use {}: {e}", dir.display());
                        Arc::new(
                            Engine::start(self.engine_dir.clone())
                                .await
                                .map_err(std::io::Error::other)?,
                        )
                    }
                };
                if self.notice.starts_with('✗') {
                    self.cfg.download_dir = self.engine_dir.clone();
                    let _ = config::save(&self.cfg);
                } else {
                    self.engine_dir = dir;
                }
            }
        }
        Ok(())
    }

    /// Take in what background tasks sent since the last frame.
    fn tick(&mut self) {
        self.answers_in();
        // Rows come and go under the cursor; keep it on a real row.
        let len = self.len();
        self.list.select(Some(
            self.list.selected().unwrap_or(0).min(len.saturating_sub(1)),
        ));
    }

    fn answers_in(&mut self) {
        while let Ok(n) = self.notices.1.try_recv() {
            match n {
                Note::Text(t) => self.notice = t,
                Note::Added(name) => {
                    if let Some(i) = self.pending.iter().position(|p| *p == name) {
                        self.pending.remove(i);
                    }
                }
            }
        }
        let Some(rx) = self.answers.as_mut() else {
            return;
        };
        let mut changed = false;
        while let Ok((source, found)) = rx.try_recv() {
            let st = match found {
                Ok(rows) => {
                    let n = rows.len();
                    self.results.extend(rows);
                    Ok(n)
                }
                Err(e) => Err(e.message),
            };
            if let Some(s) = self.status.iter_mut().find(|(s, _)| *s == source) {
                s.1 = Some(st);
            }
            changed = true;
        }
        if changed {
            // The cursor tracks a result only while results are on screen.
            let on_results = matches!(self.section(), Section::Category(_));
            let at = self
                .list
                .selected()
                .filter(|_| on_results)
                .and_then(|i| self.visible_results().get(i).map(|r| r.info_hash.clone()));
            self.results = sources::dedupe(std::mem::take(&mut self.results));
            sources::default_order(&mut self.results);
            if let Some(h) = at {
                let i = self.visible_results().iter().position(|r| r.info_hash == h);
                self.list.select(i.or(Some(0)));
            }
        }
        if self.status.iter().all(|(_, s)| s.is_some()) {
            self.answers = None;
        }
    }

    fn section(&self) -> Section {
        SECTIONS[self.section].0
    }

    fn visible_results(&self) -> Vec<&TorrentResult> {
        self.results
            .iter()
            .filter(|r| !self.hide_dead || r.seeders > 0 || !source_of(r).info().reports_health)
            .collect()
    }

    fn rows(&self) -> Vec<Row> {
        match self.section() {
            Section::Downloads => {
                let live = self
                    .items
                    .iter()
                    .filter(|i| !matches!(i.state, State::Seeding) && !done(i));
                let pending = self.pending.iter().map(|p| Row::Pending(p.clone()));
                live.cloned()
                    .map(Row::Live)
                    .chain(pending)
                    .chain(self.history.iter().cloned().map(Row::Recent))
                    .collect()
            }
            Section::Seeding => self
                .items
                .iter()
                .filter(|i| done(i))
                .cloned()
                .map(Row::Live)
                .collect(),
            Section::Category(_) => vec![],
        }
    }

    fn len(&self) -> usize {
        match self.section() {
            Section::Category(_) => self.visible_results().len(),
            _ => self.rows().len(),
        }
    }

    fn search(&mut self) {
        let Section::Category(group) = self.section() else {
            self.section = 0;
            return self.search();
        };
        let sources = Source::select(group);
        self.status = sources.iter().map(|&s| (s, None)).collect();
        self.results.clear();
        self.marked.clear();
        self.list.select(Some(0));
        self.answers = Some(sources::search(&self.query, &sources));
        self.searched = Some((self.query.clone(), self.section));
        self.focus = Focus::Content;
    }

    fn spawn(
        &self,
        job: impl Future<Output = Result<String, crate::engine::Error>> + Send + 'static,
    ) {
        let tx = self.notices.0.clone();
        tokio::spawn(async move {
            let text = job.await.unwrap_or_else(|e| format!("✗ {e}"));
            let _ = tx.send(Note::Text(text));
        });
    }

    /// Run what a key asked for. Engine calls go to tasks; their outcome comes back as a notice.
    fn apply(&mut self, engine: &Arc<Engine>, cmd: Cmd) {
        let engine = engine.clone();
        match cmd {
            Cmd::Add(magnets, dir) => self.add(engine, magnets, dir),
            Cmd::PauseOrResume(i) => self.spawn(async move {
                if i.state == State::Paused {
                    engine.resume(i.id).await?;
                    Ok(format!("Resumed {}", i.name))
                } else {
                    engine.pause(i.id).await?;
                    Ok(format!("Paused {}", i.name))
                }
            }),
            // An unfinished download's partial files go with it; a seed's files stay.
            Cmd::Cancel(i) => self.spawn(async move {
                // The row on screen is up to a tick old: decide on a fresh read, so a
                // download that finished since then keeps its files.
                let partial = engine
                    .items()
                    .iter()
                    .find(|f| f.id == i.id && f.info_hash == i.info_hash)
                    .is_some_and(|f| deletes_files(f, &engine.history()));
                engine.remove(i.id, partial).await?;
                Ok(format!(
                    "{} {}",
                    if partial {
                        "Cancelled"
                    } else {
                        "Removed (files kept)"
                    },
                    i.name
                ))
            }),
            Cmd::Forget(h) => {
                engine.forget_history(&h.info_hash);
                self.notice = format!("Removed {} from the list (files stay)", h.name);
            }
            Cmd::ClearHistory => {
                engine.clear_history();
                self.notice = "Cleared the recently downloaded list (files stay)".into();
            }
        }
    }

    /// Queue magnets or .torrent paths. `dir` None means the default folder.
    fn add(&mut self, engine: Arc<Engine>, magnets: Vec<String>, dir: Option<PathBuf>) {
        for m in magnets {
            let Some(magnet) = parse_input(&m) else {
                self.notice = "✗ not a magnet link, info hash or .torrent file".into();
                continue;
            };
            let name = sources::parse_magnet(&magnet)
                .map(|(_, n)| n)
                .unwrap_or_else(|| {
                    magnet
                        .rsplit(['/', '\\'])
                        .next()
                        .unwrap_or(&magnet)
                        .to_string()
                });
            self.pending.push(name.clone());
            let (engine, tx, dir, trackers) = (
                engine.clone(),
                self.notices.0.clone(),
                dir.clone(),
                self.cfg.trackers.clone(),
            );
            tokio::spawn(async move {
                let r = engine.add(&magnet, dir.as_deref(), &trackers).await;
                let _ = tx.send(Note::Added(name.clone()));
                let _ = tx.send(Note::Text(match r {
                    Ok(_) => format!("✓ added {name}"),
                    Err(e) => format!("✗ {name}: {e}"),
                }));
            });
        }
    }

    fn chosen(&self) -> Vec<String> {
        let v = self.visible_results();
        if self.marked.is_empty() {
            self.list
                .selected()
                .and_then(|i| v.get(i))
                .map(|r| vec![r.magnet.clone()])
                .unwrap_or_default()
        } else {
            self.results
                .iter()
                .filter(|r| self.marked.contains(&r.info_hash))
                .map(|r| r.magnet.clone())
                .collect()
        }
    }

    fn key(&mut self, k: KeyEvent) -> Option<Cmd> {
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            self.quit = true;
            return None;
        }
        if let Some(p) = self.prompt.as_mut() {
            match k.code {
                KeyCode::Esc => self.prompt = None,
                KeyCode::Enter => {
                    let p = self.prompt.take()?;
                    return self.submit(p);
                }
                KeyCode::Backspace => {
                    p.text.pop();
                }
                KeyCode::Char(c) => p.text.push(c),
                _ => {}
            }
            return None;
        }
        if self.help {
            self.help = false;
            return None;
        }
        if self.focus == Focus::Search {
            match k.code {
                KeyCode::Enter => self.search(),
                KeyCode::Esc | KeyCode::Tab | KeyCode::Down => self.focus = Focus::Content,
                KeyCode::Backspace => {
                    self.query.pop();
                }
                KeyCode::Char(c) => self.query.push(c),
                _ => {}
            }
            return None;
        }
        let len = self.len();
        let sel = self.list.selected().unwrap_or(0).min(len.saturating_sub(1));
        match k.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('?') => self.help = true,
            KeyCode::Char('/') => self.focus = Focus::Search,
            KeyCode::Char('o') => {
                let text = self.cfg.download_dir.to_string_lossy().into_owned();
                self.prompt = Some(Prompt {
                    kind: PromptKind::DefaultFolder,
                    text,
                });
            }
            KeyCode::Char('m') => {
                self.prompt = Some(Prompt {
                    kind: PromptKind::Magnet,
                    text: String::new(),
                })
            }
            KeyCode::Tab
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::Char('h')
            | KeyCode::Char('l') => {
                let to_sidebar = matches!(k.code, KeyCode::Left | KeyCode::Char('h'))
                    || (k.code == KeyCode::Tab && self.focus == Focus::Content);
                self.focus = if to_sidebar {
                    Focus::Sidebar
                } else {
                    Focus::Content
                };
            }
            KeyCode::Up | KeyCode::Char('k') if self.focus == Focus::Sidebar => {
                self.switch(self.section.saturating_sub(1))
            }
            KeyCode::Down | KeyCode::Char('j') if self.focus == Focus::Sidebar => {
                self.switch((self.section + 1).min(SECTIONS.len() - 1))
            }
            KeyCode::Enter if self.focus == Focus::Sidebar => {
                self.focus = Focus::Content;
                if matches!(self.section(), Section::Category(_))
                    && self
                        .searched
                        .as_ref()
                        .is_none_or(|(q, s)| *q != self.query || *s != self.section)
                {
                    self.search();
                }
            }
            KeyCode::Up | KeyCode::Char('k') => self.list.select(Some(sel.saturating_sub(1))),
            KeyCode::Down | KeyCode::Char('j') => {
                self.list.select(Some((sel + 1).min(len.saturating_sub(1))))
            }
            _ if self.focus == Focus::Content => return self.content_key(k.code, sel),
            _ => {}
        }
        None
    }

    fn switch(&mut self, to: usize) {
        self.section = to;
        self.list.select(Some(0));
    }

    fn content_key(&mut self, code: KeyCode, sel: usize) -> Option<Cmd> {
        match self.section() {
            Section::Category(_) => {
                let hash = self
                    .visible_results()
                    .get(sel)
                    .map(|r| (r.info_hash.clone(), r.magnet.clone()));
                match code {
                    KeyCode::Char(' ') => {
                        if let Some((h, _)) = hash
                            && !self.marked.remove(&h)
                        {
                            self.marked.insert(h);
                        }
                    }
                    KeyCode::Char('d') | KeyCode::Enter => {
                        let chosen = self.chosen();
                        self.marked.clear();
                        return Some(Cmd::Add(chosen, None));
                    }
                    KeyCode::Char('D') => {
                        let chosen = self.chosen();
                        if !chosen.is_empty() {
                            let text = self.cfg.download_dir.to_string_lossy().into_owned();
                            self.prompt = Some(Prompt {
                                kind: PromptKind::DownloadTo(chosen),
                                text,
                            });
                        }
                    }
                    KeyCode::Char('z') => {
                        self.hide_dead = !self.hide_dead;
                        self.notice = if self.hide_dead {
                            "Hiding dead torrents"
                        } else {
                            "Showing all torrents"
                        }
                        .into();
                    }
                    KeyCode::Char('y') => {
                        if let Some((_, m)) = hash {
                            // OSC 52: the terminal puts it on the clipboard, over ssh too.
                            {
                                use std::io::Write;
                                let mut out = std::io::stdout();
                                let _ = write!(out, "\x1b]52;c;{}\x07", base64(m.as_bytes()));
                                let _ = out.flush();
                            }
                            self.notice = "✓ magnet copied".into();
                        }
                    }
                    _ => {}
                }
            }
            Section::Downloads | Section::Seeding => {
                let row = self.rows().into_iter().nth(sel)?;
                return match (code, row) {
                    (KeyCode::Char('p'), Row::Live(i)) => Some(Cmd::PauseOrResume(i)),
                    (KeyCode::Char('c'), Row::Live(i)) => Some(Cmd::Cancel(i)),
                    (KeyCode::Char('c'), Row::Recent(h)) => Some(Cmd::Forget(h)),
                    (KeyCode::Char('C'), _) if self.section() == Section::Downloads => {
                        Some(Cmd::ClearHistory)
                    }
                    _ => None,
                };
            }
        }
        None
    }

    fn submit(&mut self, p: Prompt) -> Option<Cmd> {
        let text = p.text.trim().to_string();
        match p.kind {
            PromptKind::Magnet => return Some(Cmd::Add(vec![text], None)),
            PromptKind::DownloadTo(magnets) if !text.is_empty() => {
                self.marked.clear();
                return Some(Cmd::Add(magnets, Some(expand(&text))));
            }
            PromptKind::DefaultFolder if !text.is_empty() => {
                // Saved for every later run, so it must not depend on today's working folder.
                let dir = expand(&text);
                let dir = std::path::absolute(&dir).unwrap_or(dir);
                if dir == self.cfg.download_dir {
                    return None;
                }
                let cfg = Config {
                    download_dir: dir.clone(),
                    ..self.cfg.clone()
                };
                if let Err(e) = config::save(&cfg) {
                    self.notice = format!("✗ could not save config.json: {e}");
                    return None;
                }
                self.cfg = cfg;
                // librqbit fixes its default folder at start, so the loop restarts the
                // session; torrents already added keep their own folders.
                self.restart_to = Some(dir);
            }
            _ => {}
        }
        None
    }

    // ------------------------------------------------------------------ drawing

    fn draw(&mut self, f: &mut Frame) {
        let corners = if self.cfg.square_corners {
            BorderType::Plain
        } else {
            BorderType::Rounded
        };
        let block = |title: &str, on: bool| {
            Block::bordered()
                .border_type(corners)
                .border_style(Style::new().fg(if on { ACCENT } else { DIM }))
                .title(Span::styled(
                    format!(" {title} "),
                    Style::new().fg(if on { ACCENT } else { TEXT }),
                ))
        };
        let [top, mid, notice, foot] = Layout::vertical([
            Constraint::Length(3),
            Constraint::Min(5),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(f.area());
        let [side, main] =
            Layout::horizontal([Constraint::Length(14), Constraint::Min(20)]).areas(mid);

        let cursor = if self.focus == Focus::Search {
            "▏"
        } else {
            ""
        };
        let hint = if self.query.is_empty() && self.focus != Focus::Search {
            Span::styled(
                "press / to search, ↵ on empty to browse latest",
                Style::new().fg(DIM),
            )
        } else {
            Span::styled(format!("{}{cursor}", self.query), Style::new().fg(TEXT))
        };
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("❯ ", Style::new().fg(ACCENT)),
                hint,
            ]))
            .block(block("torlink", self.focus == Focus::Search)),
            top,
        );

        let side_items: Vec<ListItem> = SECTIONS
            .iter()
            .enumerate()
            .map(|(i, (s, label))| {
                let count = match s {
                    Section::Downloads => {
                        self.items.iter().filter(|i| !done(i)).count() + self.pending.len()
                    }
                    Section::Seeding => self.items.iter().filter(|i| done(i)).count(),
                    _ => 0,
                };
                let text = if count > 0 {
                    format!("{label} {count}")
                } else {
                    label.to_string()
                };
                let style = if i == self.section {
                    Style::new().fg(ACCENT).bold()
                } else {
                    Style::new().fg(TEXT)
                };
                ListItem::new(Line::styled(
                    format!("{}{text}", if i == self.section { "▌" } else { " " }),
                    style,
                ))
            })
            .collect();
        f.render_widget(
            List::new(side_items).block(block("Browse", self.focus == Focus::Sidebar)),
            side,
        );

        let on = self.focus == Focus::Content;
        match self.section() {
            Section::Category(_) => self.draw_results(f, main, block(SECTIONS[self.section].1, on)),
            _ => self.draw_rows(f, main, block(SECTIONS[self.section].1, on)),
        }

        f.render_widget(Paragraph::new(self.notice.as_str()).fg(WARN), notice);
        f.render_widget(Paragraph::new(self.footer()).fg(DIM), foot);

        if let Some(p) = &self.prompt {
            let title = match p.kind {
                PromptKind::DefaultFolder => "Default download folder",
                PromptKind::DownloadTo(_) => "Download to folder",
                PromptKind::Magnet => "Magnet link, info hash or .torrent path",
            };
            let area = centered(f.area(), 70, 3);
            f.render_widget(Clear, area);
            f.render_widget(
                Paragraph::new(format!("{}▏", p.text))
                    .fg(TEXT)
                    .block(block(title, true)),
                area,
            );
        }
        if self.help {
            let mut lines = vec![];
            for (title, keys) in HELP {
                lines.push(Line::styled(*title, Style::new().fg(ACCENT).bold()));
                for (k, label) in *keys {
                    lines.push(Line::from(vec![
                        Span::styled(format!("  {k:<10}"), Style::new().fg(ACCENT)),
                        Span::raw(*label),
                    ]));
                }
                lines.push(Line::raw(""));
            }
            let area = centered(f.area(), 60, lines.len() as u16 + 2);
            f.render_widget(Clear, area);
            f.render_widget(
                Paragraph::new(lines).fg(TEXT).block(block("Keys", true)),
                area,
            );
        }
    }

    fn footer(&self) -> String {
        let keys = match (self.focus, self.section()) {
            (Focus::Search, _) => "↵ search · esc back",
            (Focus::Sidebar, _) => "↑↓ move · ↵ open · tab switch · ? keys · q quit",
            (_, Section::Category(_)) => {
                "↑↓ move · ␣ mark · d download · D to folder · / search · ? keys"
            }
            (_, Section::Downloads) => "p pause/resume · c cancel/remove · tab switch · ? keys",
            (_, Section::Seeding) => "p pause/resume · c stop seeding · tab switch · ? keys",
        };
        format!(" {keys}")
    }

    fn draw_results(&mut self, f: &mut Frame, area: Rect, block: Block) {
        let mut status: Vec<Span> = vec![];
        for (s, st) in &self.status {
            let (mark, color) = match st {
                None => ("·", DIM),
                Some(Ok(_)) => ("✓", GOOD),
                Some(Err(_)) => ("✗ offline", BAD),
            };
            status.push(Span::styled(
                format!("{} {mark}  ", s.info().label),
                Style::new().fg(color),
            ));
        }
        let block = block.title_bottom(Line::from(status));
        let rows = self.visible_results();
        if rows.is_empty() {
            let msg = match (&self.searched, self.answers.is_some()) {
                (None, _) => "Type a search and press ↵. An empty search shows the latest uploads.",
                (_, true) => "Searching…",
                _ => "Nothing found.",
            };
            f.render_widget(Paragraph::new(msg).fg(DIM).block(block), area);
            return;
        }
        let name_w = (area.width as usize).saturating_sub(34).max(10);
        let items: Vec<ListItem> = rows
            .iter()
            .map(|r| {
                let mark = if self.marked.contains(&r.info_hash) {
                    "● "
                } else {
                    "  "
                };
                let info = source_of(r).info();
                let seeds = if r.seeders == 0 && !info.reports_health {
                    "?".into()
                } else {
                    r.seeders.to_string()
                };
                let seed_color = if r.seeders > 0 {
                    GOOD
                } else if info.reports_health {
                    BAD
                } else {
                    DIM
                };
                ListItem::new(Line::from(vec![
                    Span::styled(mark, Style::new().fg(ACCENT)),
                    Span::styled(
                        format!("{:<w$}", clip(&r.name, name_w), w = name_w),
                        Style::new().fg(TEXT),
                    ),
                    Span::styled(format!("{:>10} ", size(r.size_bytes)), Style::new().fg(DIM)),
                    Span::styled(format!("{seeds:>6}↑ "), Style::new().fg(seed_color)),
                    Span::styled(
                        format!("{:<6}", info.label.chars().take(6).collect::<String>()),
                        Style::new().fg(DIM),
                    ),
                ]))
            })
            .collect();
        let list = List::new(items).block(block).highlight_style(
            Style::new()
                .bg(Color::Rgb(0x2a, 0x24, 0x3a))
                .add_modifier(Modifier::BOLD),
        );
        f.render_stateful_widget(list, area, &mut self.list);
    }

    fn draw_rows(&mut self, f: &mut Frame, area: Rect, block: Block) {
        let rows = self.rows();
        if rows.is_empty() {
            let msg = if self.section() == Section::Seeding {
                "Nothing seeding yet."
            } else {
                "No downloads yet. Search and press d."
            };
            f.render_widget(Paragraph::new(msg).fg(DIM).block(block), area);
            return;
        }
        let name_w = (area.width as usize).saturating_sub(40).max(10);
        let items: Vec<ListItem> = rows
            .iter()
            .map(|row| match row {
                Row::Live(i) => {
                    let pct = (i.done_bytes * 100).checked_div(i.total_bytes).unwrap_or(0);
                    let (state, color) = match i.state {
                        State::Starting => ("checking".to_string(), DIM),
                        State::Paused => ("⏸ paused".into(), WARN),
                        State::Failed => {
                            (format!("✗ {}", i.error.as_deref().unwrap_or("failed")), BAD)
                        }
                        State::Seeding => (
                            format!("↑ {}  {} up", speed(i.up_speed), size(i.uploaded_bytes)),
                            GOOD,
                        ),
                        State::Downloading => {
                            let eta = i.eta_secs.map(eta).unwrap_or_default();
                            (
                                format!("↓ {} • {} {eta}", speed(i.down_speed), i.peers),
                                TEXT,
                            )
                        }
                    };
                    let bar = if done(i) {
                        String::new()
                    } else {
                        format!("{} {pct:>3}% ", bar(pct, 10))
                    };
                    ListItem::new(Line::from(vec![
                        Span::styled(
                            format!("{:<w$} ", clip(&i.name, name_w), w = name_w),
                            Style::new().fg(TEXT),
                        ),
                        Span::styled(bar, Style::new().fg(ACCENT)),
                        Span::styled(state, Style::new().fg(color)),
                    ]))
                }
                Row::Pending(name) => ListItem::new(Line::from(vec![
                    Span::styled(
                        format!("{:<w$} ", clip(name, name_w), w = name_w),
                        Style::new().fg(TEXT),
                    ),
                    Span::styled("finding peers for the details…", Style::new().fg(DIM)),
                ])),
                Row::Recent(h) => ListItem::new(Line::from(vec![
                    Span::styled(
                        format!("{:<w$} ", clip(&h.name, name_w), w = name_w),
                        Style::new().fg(DIM),
                    ),
                    Span::styled(
                        format!("✓ {}  {}", size(h.size_bytes), h.dir.display()),
                        Style::new().fg(DIM),
                    ),
                ])),
            })
            .collect();
        let list = List::new(items).block(block).highlight_style(
            Style::new()
                .bg(Color::Rgb(0x2a, 0x24, 0x3a))
                .add_modifier(Modifier::BOLD),
        );
        f.render_stateful_widget(list, area, &mut self.list);
    }
}

fn done(i: &Item) -> bool {
    i.state == State::Seeding
        || (i.state == State::Paused && i.total_bytes > 0 && i.done_bytes == i.total_bytes)
}

/// Whether cancelling `i` deletes its files. Only bytes a download was still fetching go:
/// never while files are being checked, after a failure, once every byte is in, or for a
/// torrent that already finished once (its files are the user's, even if some went missing).
fn deletes_files(i: &Item, history: &[HistoryItem]) -> bool {
    matches!(i.state, State::Downloading | State::Paused)
        && i.done_bytes < i.total_bytes
        && !history.iter().any(|h| h.info_hash == i.info_hash)
}

fn source_of(r: &TorrentResult) -> Source {
    Source::ALL
        .into_iter()
        .find(|s| s.info().id == r.source)
        .unwrap_or(Source::ALL[0])
}

/// A magnet link, a bare info hash or a .torrent path or URL, as something the engine can add.
pub fn parse_input(input: &str) -> Option<String> {
    let s = input.trim().trim_matches(['"', '\'']);
    if sources::parse_magnet(s).is_some() || s.starts_with("http://") || s.starts_with("https://") {
        return Some(s.to_string());
    }
    let hex40 = s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit());
    let b32 = s.len() == 32
        && s.bytes()
            .all(|b| b.is_ascii_alphabetic() || (b'2'..=b'7').contains(&b));
    if hex40 || b32 {
        let h = sources::normalize_info_hash(s);
        return Some(sources::build_magnet(&h, &h));
    }
    let path = expand(s);
    path.is_file().then(|| path.to_string_lossy().into_owned())
}

fn expand(p: &str) -> PathBuf {
    match p.strip_prefix("~/").or((p == "~").then_some("")) {
        Some(rest) => std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default()
            .join(rest),
        None => PathBuf::from(p),
    }
}

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    )
}

fn clip(s: &str, w: usize) -> String {
    if s.chars().count() <= w {
        s.to_string()
    } else {
        s.chars().take(w.saturating_sub(1)).chain(['…']).collect()
    }
}

fn bar(pct: u64, w: u64) -> String {
    let pct = pct.min(100);
    let full = (pct * w / 100) as usize;
    format!("{}{}", "█".repeat(full), "░".repeat(w as usize - full))
}

/// Same units and rounding as the Node build's formatBytes.
fn size(bytes: u64) -> String {
    if bytes == 0 {
        return "0 B".into();
    }
    let units = ["B", "KB", "MB", "GB", "TB"];
    let (mut n, mut i) = (bytes as f64, 0);
    while n >= 1024.0 && i < units.len() - 1 {
        n /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n:.0} B")
    } else {
        format!("{n:.2} {}", units[i])
    }
}

fn speed(bps: f64) -> String {
    if bps <= 0.0 {
        return "0 B/s".into();
    }
    let units = ["B/s", "KB/s", "MB/s", "GB/s"];
    let (mut n, mut i) = (bps, 0);
    while n >= 1024.0 && i < units.len() - 1 {
        n /= 1024.0;
        i += 1;
    }
    if n < 10.0 && i > 0 {
        format!("{n:.1} {}", units[i])
    } else {
        format!("{n:.0} {}", units[i])
    }
}

fn eta(s: u64) -> String {
    match s {
        0..60 => format!("{s}s left"),
        60..3600 => format!("{}m left", s / 60),
        _ => format!("{}h{}m left", s / 3600, s % 3600 / 60),
    }
}

fn base64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in bytes.chunks(3) {
        let n = c
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | (b as u32) << (16 - 8 * i));
        for i in 0..4 {
            out.push(if i <= c.len() {
                T[(n >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_match_node() {
        assert_eq!(size(0), "0 B");
        assert_eq!(size(1536), "1.50 KB");
        assert_eq!(speed(5.0 * 1024.0 * 1024.0), "5.0 MB/s");
        assert_eq!(speed(50.0 * 1024.0), "50 KB/s");
        assert_eq!(eta(3725), "1h2m left");
    }

    #[test]
    fn base64_pads() {
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"magnet:?xt"), "bWFnbmV0Oj94dA==");
    }

    #[test]
    fn input_forms() {
        let hex = "abcdef0123456789abcdef0123456789abcdef01";
        assert!(
            parse_input(hex)
                .unwrap()
                .starts_with(&format!("magnet:?xt=urn:btih:{hex}"))
        );
        let m = format!("magnet:?xt=urn:btih:{hex}&dn=x");
        assert_eq!(parse_input(&format!(" '{m}' ")).unwrap(), m);
        assert_eq!(parse_input("not a thing"), None);
        assert_eq!(clip("abcdef", 4), "abc…");
    }
}
