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
    let tx = app.notices.0.clone();
    tokio::spawn(async move {
        if let Some(tag) = crate::update::check().await {
            let _ = tx.send(Note::Text(format!(
                "torlnk {tag} is out: quit and run `torlnk update`"
            )));
        }
    });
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
            .block(block(
                // Always visible, so nobody believes they are proxied when they are not.
                if config::proxy().is_some() {
                    "torlnk · proxy on"
                } else {
                    "torlnk"
                },
                self.focus == Focus::Search,
            )),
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

    // ------------------------------------------------------------ fixtures

    fn app() -> App {
        App::new(Config {
            download_dir: PathBuf::from("/nonexistent/torlnk-test"),
            trackers: vec![],
            square_corners: false,
        })
    }

    fn item(id: usize, state: State, done_bytes: u64, total_bytes: u64) -> Item {
        Item {
            id,
            info_hash: format!("{id:040x}"),
            name: format!("item {id}"),
            state,
            done_bytes,
            total_bytes,
            uploaded_bytes: 0,
            down_speed: 1000.0,
            up_speed: 0.0,
            peers: 3,
            eta_secs: Some(90),
            error: None,
        }
    }

    fn hist(hash: &str) -> HistoryItem {
        HistoryItem {
            info_hash: hash.into(),
            name: format!("done {hash}"),
            dir: PathBuf::from("/x"),
            size_bytes: 10,
            finished_at: 0,
        }
    }

    fn result(hash: &str, seeders: u64, source: &'static str) -> TorrentResult {
        let mut r = TorrentResult::new(source, hash.into(), format!("name {hash}"));
        r.seeders = seeders;
        r
    }

    fn press(a: &mut App, code: KeyCode) -> Option<Cmd> {
        a.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn type_text(a: &mut App, text: &str) {
        for c in text.chars() {
            press(a, KeyCode::Char(c));
        }
    }

    /// An app on the Downloads list: one live download, one pending add, one finished.
    fn downloads() -> App {
        let mut a = app();
        a.section = 5;
        a.focus = Focus::Content;
        a.items = vec![
            item(1, State::Downloading, 5, 10),
            item(2, State::Seeding, 10, 10),
        ];
        a.pending = vec!["pending".into()];
        a.history = vec![hist("h1")];
        a.tick();
        a
    }

    /// An app on the All results list with three rows; "dead" has no seeders on a source
    /// that reports health, "unknown" none on one that does not.
    fn results() -> App {
        let mut a = app();
        a.focus = Focus::Content;
        a.results = vec![
            result("live", 5, "yts"),
            result("dead", 0, "yts"),
            result("unknown", 0, "fitgirl"),
        ];
        a.searched = Some((String::new(), 0));
        a.tick();
        a
    }

    fn screen(a: &mut App, w: u16, h: u16) -> String {
        let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
        t.draw(|f| a.draw(f)).unwrap();
        t.backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect()
    }

    // ------------------------------------------------------- delete guard

    #[test]
    fn cancel_deletes_only_partial_downloads() {
        let partial = |s| deletes_files(&item(1, s, 5, 10), &[]);
        assert!(partial(State::Downloading));
        assert!(partial(State::Paused));
        // Being checked, failed or seeding: the bytes may be the user's.
        assert!(!partial(State::Starting));
        assert!(!partial(State::Failed));
        assert!(!partial(State::Seeding));
        // Every byte in, or no metadata yet.
        assert!(!deletes_files(&item(1, State::Downloading, 10, 10), &[]));
        assert!(!deletes_files(&item(1, State::Paused, 0, 0), &[]));
        // Finished once before: never, even if some files went missing since.
        let i = item(1, State::Downloading, 5, 10);
        assert!(!deletes_files(&i, &[hist(&i.info_hash)]));
        assert!(deletes_files(&i, &[hist("other")]));
    }

    #[test]
    fn done_means_seeding_or_paused_complete() {
        assert!(done(&item(1, State::Seeding, 0, 0)));
        assert!(done(&item(1, State::Paused, 10, 10)));
        assert!(!done(&item(1, State::Paused, 0, 0)));
        assert!(!done(&item(1, State::Paused, 5, 10)));
        assert!(!done(&item(1, State::Downloading, 10, 10)));
    }

    // ------------------------------------------------------------- rows

    #[test]
    fn rows_split_downloads_and_seeding() {
        let mut a = downloads();
        let r = a.rows();
        assert_eq!(r.len(), 3);
        assert!(matches!(&r[0], Row::Live(i) if i.id == 1));
        assert!(matches!(&r[1], Row::Pending(n) if n == "pending"));
        assert!(matches!(&r[2], Row::Recent(h) if h.info_hash == "h1"));
        a.section = 6;
        let r = a.rows();
        assert_eq!(r.len(), 1);
        assert!(matches!(&r[0], Row::Live(i) if i.id == 2));
        a.section = 0;
        assert!(a.rows().is_empty());
    }

    // ------------------------------------------------------------- keys

    #[test]
    fn ctrl_c_quits_even_from_a_prompt() {
        let mut a = app();
        a.focus = Focus::Content;
        press(&mut a, KeyCode::Char('m'));
        assert!(a.prompt.is_some());
        a.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(a.quit);
    }

    #[test]
    fn search_bar_takes_text_and_hands_focus_back() {
        let mut a = app();
        assert!(a.focus == Focus::Search);
        type_text(&mut a, "q?/x");
        press(&mut a, KeyCode::Backspace);
        assert_eq!(a.query, "q?/");
        assert!(!a.quit && !a.help);
        for k in [KeyCode::Esc, KeyCode::Tab, KeyCode::Down] {
            a.focus = Focus::Search;
            press(&mut a, k);
            assert!(a.focus == Focus::Content);
        }
    }

    #[test]
    fn panes_switch_like_node() {
        let mut a = app();
        a.focus = Focus::Content;
        press(&mut a, KeyCode::Tab);
        assert!(a.focus == Focus::Sidebar);
        press(&mut a, KeyCode::Tab);
        assert!(a.focus == Focus::Content);
        for (k, to) in [
            (KeyCode::Left, Focus::Sidebar),
            (KeyCode::Right, Focus::Content),
            (KeyCode::Char('h'), Focus::Sidebar),
            (KeyCode::Char('l'), Focus::Content),
        ] {
            press(&mut a, k);
            assert!(a.focus == to);
        }
        press(&mut a, KeyCode::Char('/'));
        assert!(a.focus == Focus::Search);
    }

    #[test]
    fn sidebar_moves_between_sections_within_bounds() {
        let mut a = app();
        a.focus = Focus::Sidebar;
        a.list.select(Some(4));
        press(&mut a, KeyCode::Up);
        assert_eq!(a.section, 0);
        assert_eq!(a.list.selected(), Some(0));
        for _ in 0..20 {
            press(&mut a, KeyCode::Char('j'));
        }
        assert_eq!(a.section, SECTIONS.len() - 1);
        press(&mut a, KeyCode::Char('k'));
        assert!(a.section() == Section::Downloads);
        // Opening Downloads only moves focus; it never starts a search.
        press(&mut a, KeyCode::Enter);
        assert!(a.focus == Focus::Content);
        assert!(a.searched.is_none() && a.answers.is_none());
    }

    #[test]
    fn help_closes_on_any_key_without_acting_on_it() {
        let mut a = app();
        a.focus = Focus::Content;
        press(&mut a, KeyCode::Char('?'));
        assert!(a.help);
        press(&mut a, KeyCode::Char('q'));
        assert!(!a.help && !a.quit);
        press(&mut a, KeyCode::Char('q'));
        assert!(a.quit);
    }

    #[test]
    fn list_cursor_stays_on_a_row() {
        let mut a = downloads();
        press(&mut a, KeyCode::Up);
        assert_eq!(a.list.selected(), Some(0));
        for _ in 0..10 {
            press(&mut a, KeyCode::Down);
        }
        assert_eq!(a.list.selected(), Some(2));
        // Rows vanish under the cursor: the next tick pulls it back.
        a.history.clear();
        a.pending.clear();
        a.tick();
        assert_eq!(a.list.selected(), Some(0));
        // An empty list still has a cursor at 0, and moving does not underflow.
        a.items.clear();
        a.tick();
        press(&mut a, KeyCode::Down);
        assert_eq!(a.list.selected(), Some(0));
        assert!(press(&mut a, KeyCode::Char('c')).is_none());
    }

    #[test]
    fn download_keys_act_on_the_row_under_the_cursor() {
        let mut a = downloads();
        assert!(
            matches!(press(&mut a, KeyCode::Char('p')), Some(Cmd::PauseOrResume(i)) if i.id == 1)
        );
        assert!(matches!(press(&mut a, KeyCode::Char('c')), Some(Cmd::Cancel(i)) if i.id == 1));
        press(&mut a, KeyCode::Down);
        // A pending add has nothing to pause or cancel yet.
        assert!(press(&mut a, KeyCode::Char('p')).is_none());
        assert!(press(&mut a, KeyCode::Char('c')).is_none());
        press(&mut a, KeyCode::Down);
        assert!(
            matches!(press(&mut a, KeyCode::Char('c')), Some(Cmd::Forget(h)) if h.info_hash == "h1")
        );
        assert!(press(&mut a, KeyCode::Char('p')).is_none());
        assert!(matches!(
            press(&mut a, KeyCode::Char('C')),
            Some(Cmd::ClearHistory)
        ));
        // The cursor past the end (rows just vanished) acts on the last row.
        a.list.select(Some(99));
        assert!(matches!(
            press(&mut a, KeyCode::Char('c')),
            Some(Cmd::Forget(_))
        ));
    }

    #[test]
    fn seeding_keys() {
        let mut a = downloads();
        a.section = 6;
        a.tick();
        assert!(matches!(press(&mut a, KeyCode::Char('c')), Some(Cmd::Cancel(i)) if i.id == 2));
        assert!(
            matches!(press(&mut a, KeyCode::Char('p')), Some(Cmd::PauseOrResume(i)) if i.id == 2)
        );
        // Clearing history belongs to Downloads only.
        assert!(press(&mut a, KeyCode::Char('C')).is_none());
    }

    #[test]
    fn sidebar_never_reaches_row_actions() {
        let mut a = downloads();
        a.focus = Focus::Sidebar;
        for c in ['c', 'C', 'p', 'd', ' '] {
            assert!(press(&mut a, KeyCode::Char(c)).is_none());
        }
    }

    #[test]
    fn mark_and_download_a_batch() {
        let mut a = results();
        press(&mut a, KeyCode::Char(' '));
        press(&mut a, KeyCode::Down);
        press(&mut a, KeyCode::Char(' '));
        press(&mut a, KeyCode::Down);
        press(&mut a, KeyCode::Char(' '));
        press(&mut a, KeyCode::Char(' ')); // unmark again
        assert_eq!(a.marked.len(), 2);
        let Some(Cmd::Add(m, None)) = press(&mut a, KeyCode::Char('d')) else {
            panic!("d should add");
        };
        assert_eq!(m.len(), 2);
        assert!(m.iter().any(|m| m.contains("live")) && m.iter().any(|m| m.contains("dead")));
        assert!(a.marked.is_empty());
    }

    #[test]
    fn download_without_marks_takes_the_cursor_row() {
        let mut a = results();
        press(&mut a, KeyCode::Down);
        let Some(Cmd::Add(m, None)) = press(&mut a, KeyCode::Enter) else {
            panic!("enter should add");
        };
        assert_eq!(m, vec![a.visible_results()[1].magnet.clone()]);
        // Nothing to take on an empty list.
        a.results.clear();
        assert!(matches!(press(&mut a, KeyCode::Char('d')), Some(Cmd::Add(m, _)) if m.is_empty()));
        press(&mut a, KeyCode::Char('D'));
        assert!(a.prompt.is_none());
    }

    #[test]
    fn download_to_folder_prompt() {
        let mut a = results();
        press(&mut a, KeyCode::Char(' '));
        press(&mut a, KeyCode::Char('D'));
        assert!(
            matches!(&a.prompt, Some(Prompt { kind: PromptKind::DownloadTo(m), text }) if m.len() == 1 && text == "/nonexistent/torlnk-test")
        );
        // Esc keeps the marks for another try.
        press(&mut a, KeyCode::Esc);
        assert!(a.prompt.is_none());
        assert_eq!(a.marked.len(), 1);
        press(&mut a, KeyCode::Char('D'));
        // An emptied folder does nothing.
        for _ in 0..40 {
            press(&mut a, KeyCode::Backspace);
        }
        assert!(press(&mut a, KeyCode::Enter).is_none());
        assert_eq!(a.marked.len(), 1);
        press(&mut a, KeyCode::Char('D'));
        for _ in 0..40 {
            press(&mut a, KeyCode::Backspace);
        }
        type_text(&mut a, " /srv/t ");
        let Some(Cmd::Add(m, Some(dir))) = press(&mut a, KeyCode::Enter) else {
            panic!("enter should add to the folder");
        };
        assert_eq!((m.len(), dir), (1, PathBuf::from("/srv/t")));
        assert!(a.marked.is_empty());
    }

    #[test]
    fn hide_dead_keeps_sources_without_health() {
        let mut a = results();
        press(&mut a, KeyCode::Char('z'));
        let names: Vec<_> = a
            .visible_results()
            .iter()
            .map(|r| r.info_hash.clone())
            .collect();
        assert_eq!(names, ["live", "unknown"]);
        assert_eq!(a.notice, "Hiding dead torrents");
        press(&mut a, KeyCode::Char('z'));
        assert_eq!(a.visible_results().len(), 3);
    }

    #[test]
    fn magnet_prompt_returns_what_was_typed() {
        let mut a = app();
        a.focus = Focus::Sidebar;
        press(&mut a, KeyCode::Char('m'));
        // Letters that are keys elsewhere are text here.
        type_text(&mut a, "qcx");
        press(&mut a, KeyCode::Backspace);
        assert!(!a.quit);
        let Some(Cmd::Add(m, None)) = press(&mut a, KeyCode::Enter) else {
            panic!("enter should add");
        };
        assert_eq!(m, ["qc"]);
        assert!(a.prompt.is_none());
    }

    #[test]
    fn folder_prompt_on_the_same_folder_restarts_nothing() {
        let mut a = app();
        a.focus = Focus::Content;
        press(&mut a, KeyCode::Char('o'));
        assert!(press(&mut a, KeyCode::Enter).is_none());
        assert!(a.restart_to.is_none());
        // Emptied: nothing either.
        press(&mut a, KeyCode::Char('o'));
        a.prompt.as_mut().unwrap().text.clear();
        assert!(press(&mut a, KeyCode::Enter).is_none());
        assert!(a.restart_to.is_none());
    }

    // ------------------------------------------------- background answers

    #[test]
    fn notes_from_tasks() {
        let mut a = app();
        a.pending = vec!["same".into(), "same".into()];
        a.notices.0.send(Note::Added("same".into())).ok();
        a.notices.0.send(Note::Text("✓ added same".into())).ok();
        a.tick();
        // One add finished; the other with the same name is still running.
        assert_eq!(a.pending, ["same"]);
        assert_eq!(a.notice, "✓ added same");
    }

    #[test]
    fn streamed_results_keep_the_cursor_on_its_row() {
        let mut a = app();
        a.focus = Focus::Content;
        let (tx, rx) = mpsc::unbounded_channel();
        a.answers = Some(rx);
        a.status = vec![(Source::Yts, None), (Source::Nyaa, None)];
        tx.send((
            Source::Yts,
            Ok(vec![result("a", 1, "yts"), result("b", 2, "yts")]),
        ))
        .ok();
        a.tick();
        let at = a.list.selected().unwrap();
        let hash = a.visible_results()[at].info_hash.clone();
        // A busier row arrives and sorts in front: the cursor follows its row.
        tx.send((Source::Nyaa, Ok(vec![result("c", 100, "nyaa")])))
            .ok();
        a.tick();
        let at = a.list.selected().unwrap();
        assert_eq!(a.visible_results()[at].info_hash, hash);
        assert_eq!(a.results.len(), 3);
        // Every source answered: the search is over.
        assert!(a.answers.is_none());
    }

    #[test]
    fn streamed_results_leave_the_downloads_cursor_alone() {
        let mut a = downloads();
        a.list.select(Some(2));
        let (tx, rx) = mpsc::unbounded_channel();
        a.answers = Some(rx);
        a.status = vec![(Source::Yts, None), (Source::Nyaa, None)];
        tx.send((
            Source::Yts,
            Ok(vec![
                result("a", 1, "yts"),
                result("b", 9, "yts"),
                result("c", 5, "yts"),
            ]),
        ))
        .ok();
        a.tick();
        assert_eq!(a.list.selected(), Some(2));
    }

    // ------------------------------------------------------------ drawing

    #[test]
    fn draws_at_any_size_without_panicking() {
        let sizes = [(1, 1), (2, 2), (20, 5), (40, 10), (80, 24), (200, 60)];
        for (w, h) in sizes {
            for section in 0..SECTIONS.len() {
                for overlay in 0..3 {
                    let mut a = if section < 5 { results() } else { downloads() };
                    a.section = section;
                    a.items.push(item(3, State::Failed, 0, 0));
                    a.items.push(item(4, State::Paused, 1, 3));
                    a.items.push(item(5, State::Starting, 0, 0));
                    a.status = vec![(Source::Yts, Some(Ok(1))), (Source::Nyaa, None)];
                    a.query = "x".repeat(300);
                    a.notice = "n".repeat(300);
                    a.help = overlay == 1;
                    if overlay == 2 {
                        a.prompt = Some(Prompt {
                            kind: PromptKind::Magnet,
                            text: "m".repeat(300),
                        });
                    }
                    a.tick();
                    screen(&mut a, w, h);
                }
            }
        }
    }

    #[test]
    fn draws_the_parts_a_user_needs() {
        let mut a = downloads();
        let s = screen(&mut a, 80, 24);
        for want in [
            "torlnk",
            "Browse",
            "Downloads 2",
            "Seeding 1",
            "item 1",
            "pending",
            "c cancel/remove",
        ] {
            assert!(s.contains(want), "{want:?} missing from the screen");
        }
        let mut a = results();
        let s = screen(&mut a, 80, 24);
        for want in ["name live", "YTS", "d download"] {
            assert!(s.contains(want), "{want:?} missing from the screen");
        }
        a.results.clear();
        assert!(screen(&mut a, 80, 24).contains("Nothing found."));
        a.searched = None;
        assert!(screen(&mut a, 120, 24).contains("Type a search"));
        a.help = true;
        assert!(screen(&mut a, 80, 30).contains("Mark for batch"));
    }

    // -------------------------------------------------------- pure helpers

    #[test]
    fn centered_stays_inside_the_area() {
        let area = Rect::new(2, 3, 10, 4);
        assert_eq!(centered(area, 70, 30), area);
        assert_eq!(centered(area, 4, 2), Rect::new(5, 4, 4, 2));
        assert_eq!(centered(Rect::new(0, 0, 0, 0), 5, 5), Rect::new(0, 0, 0, 0));
    }

    #[test]
    fn clip_and_bar_edges() {
        assert_eq!(clip("abc", 3), "abc");
        assert_eq!(clip("åäö€x", 3), "åä…");
        assert_eq!(clip("abc", 1), "…");
        assert_eq!(clip("abc", 0), "…");
        assert_eq!(bar(0, 4), "░░░░");
        assert_eq!(bar(50, 4), "██░░");
        assert_eq!(bar(250, 4), "████");
    }

    #[test]
    fn unit_edges() {
        assert_eq!(size(1023), "1023 B");
        assert_eq!(size(1024), "1.00 KB");
        assert_eq!(size(u64::MAX), "16777216.00 TB");
        assert_eq!(speed(0.0), "0 B/s");
        assert_eq!(speed(-5.0), "0 B/s");
        assert_eq!(speed(512.0), "512 B/s");
        assert_eq!(eta(59), "59s left");
        assert_eq!(eta(60), "1m left");
        assert_eq!(eta(3600), "1h0m left");
    }

    #[test]
    fn expand_home() {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        assert_eq!(expand("~/x"), home.join("x"));
        assert_eq!(expand("~"), home);
        assert_eq!(expand("~x"), PathBuf::from("~x"));
        assert_eq!(expand("a/~/b"), PathBuf::from("a/~/b"));
    }

    #[test]
    fn more_input_forms() {
        let b32 = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
        assert!(
            parse_input(b32)
                .unwrap()
                .starts_with("magnet:?xt=urn:btih:")
        );
        // 40 characters, not all hex.
        assert_eq!(parse_input(&"g".repeat(40)), None);
        assert_eq!(
            parse_input("https://x.org/a.torrent").as_deref(),
            Some("https://x.org/a.torrent")
        );
        let file = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
        assert_eq!(parse_input(&format!("\"{file}\"")).as_deref(), Some(file));
        // A folder is not a .torrent file.
        assert_eq!(parse_input(env!("CARGO_MANIFEST_DIR")), None);
        assert_eq!(parse_input(""), None);
    }
}
