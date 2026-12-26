mod app;
mod connection;
mod editor;
mod markdown;
mod text;
mod view;

use anyhow::Result;
use app::App;
use connection::Connection;
use crossterm::{
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, EventStream,
        KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
};
use futures_util::StreamExt;
use rholet_client::Endpoint;
use rholet_protocol::SessionId;
use std::{io::stdout, time::Duration};
use tokio::{sync::mpsc, time::sleep};

const SPINNER_INTERVAL: Duration = Duration::from_millis(120);

struct Screen;

impl Screen {
    fn enter() -> Result<(Self, ratatui::DefaultTerminal)> {
        let terminal = ratatui::try_init()?;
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

pub async fn run(endpoint: Endpoint, session: SessionId) -> Result<()> {
    let (messages, mut inbox) = mpsc::unbounded_channel();
    let connection = Connection::open(endpoint, session, messages).await?;
    let mut app = App::new(connection);
    let (_screen, mut terminal) = Screen::enter()?;
    let mut input = EventStream::new();
    while !app.quit {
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
            () = sleep(SPINNER_INTERVAL), if app.is_busy() => app.tick(),
        }
    }
    Ok(())
}
