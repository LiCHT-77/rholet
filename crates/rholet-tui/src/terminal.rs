use crate::app;
use crate::connection;
use crate::hyperlink;
use crate::resume;
use crate::status;
use crate::view;
use anyhow::Result;
use crossterm::{
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, EventStream,
        KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{EnterAlternateScreen, enable_raw_mode},
};
use futures_util::StreamExt;
use ratatui::backend::CrosstermBackend;
use rholet_client::Endpoint;
use rholet_protocol::SessionId;
use rustix::process::Signal;
use std::{
    io::{Stdout, stdout},
    panic,
    time::Duration,
};
use tokio::{
    signal::unix::{self, SignalKind},
    sync::mpsc,
    time::sleep,
};

const SPINNER_INTERVAL: Duration = Duration::from_millis(120);

type TuiBackend = hyperlink::HyperlinkBackend<CrosstermBackend<Stdout>>;
type TuiTerminal = ratatui::Terminal<TuiBackend>;

struct Screen;

impl Screen {
    fn enter() -> Result<(Self, TuiTerminal)> {
        let hook = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            ratatui::restore();
            hook(info);
        }));
        enable_raw_mode()?;
        execute!(stdout(), EnterAlternateScreen)?;
        let backend = CrosstermBackend::new(stdout());
        let terminal = ratatui::Terminal::new(hyperlink::HyperlinkBackend::new(backend))?;
        let screen = Self;
        execute!(
            stdout(),
            EnableBracketedPaste,
            EnableMouseCapture,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
        Ok((screen, terminal))
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(
            stdout(),
            PopKeyboardEnhancementFlags,
            DisableMouseCapture,
            DisableBracketedPaste
        );
        ratatui::restore();
    }
}

pub async fn run(
    endpoint: Endpoint,
    session: SessionId,
    mut resume: Option<resume::ProgramResume>,
) -> Result<()> {
    let (messages, mut inbox) = mpsc::unbounded_channel();
    let connection = connection::Connection::open(endpoint, session, messages).await?;
    let mut app = app::App::new(connection);
    let mut status = status::ProgramStatus::new();
    let (_screen, mut terminal) = Screen::enter()?;
    let mut input = EventStream::new();
    #[cfg(unix)]
    let mut continued = unix::signal(SignalKind::from_raw(Signal::CONT.as_raw()))?;
    while !app.quit {
        if let Some(resume) = &mut resume {
            resume.report(&app.connection.session);
        }
        if matches!(&app.link, app::Link::Stopped) {
            status.report_stopped();
        } else {
            match &app.live {
                Some(live) => status.report(&live.0),
                None => status.clear(),
            }
        }
        terminal.draw(|frame| view::draw(&mut app, frame))?;
        tokio::select! {
            event = input.next() => match event {
                Some(event) => app.on_terminal(event?),
                None => break,
            },
            Some(message) = inbox.recv() => {
                app.on_message(message);
                while let Ok(message) = inbox.try_recv() {
                    app.on_message(message);
                }
            }
            #[cfg(unix)]
            _ = continued.recv() => {
                if let Some(resume) = &mut resume {
                    resume.report_again(&app.connection.session);
                }
            }
            () = sleep(SPINNER_INTERVAL), if app.is_busy() => app.tick(),
        }
    }
    if app.quit {
        status.clear();
        if let Some(resume) = &mut resume {
            resume.clear();
        }
    }
    Ok(())
}
