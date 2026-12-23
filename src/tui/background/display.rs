use std::cell::RefCell;
use std::io::{self, Write};
use std::rc::Rc;

use anyhow::{Result, ensure};
use crossterm::QueueableCommand;
use crossterm::terminal::{Clear, ClearType};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use ratatui::{Terminal, TerminalOptions, Viewport};

use super::super::{App, render};

#[derive(Clone, Default)]
struct Output(Rc<RefCell<Vec<u8>>>);

impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) struct Display {
    terminal: Terminal<CrosstermBackend<Output>>,
    output: Output,
    height: u16,
}

impl Display {
    pub fn validate(width: u16, height: u16) -> Result<()> {
        let cells = u32::from(width) * u32::from(height);
        ensure!((1..=262144).contains(&cells), "неверный размер окна TUI");
        Ok(())
    }

    pub fn new(width: u16, height: u16) -> Result<Self> {
        Self::validate(width, height)?;
        let mut output = Output::default();
        output.queue(Clear(ClearType::All))?;
        // Terminal::resize would query the owner's nonexistent TTY when clearing.
        let viewport = Viewport::Fixed(Rect::new(0, 0, width, height));
        let backend = CrosstermBackend::new(output.clone());
        let terminal = Terminal::with_options(backend, TerminalOptions { viewport })?;
        Ok(Self {
            terminal,
            output,
            height,
        })
    }

    pub fn draw(&mut self, app: &mut App) -> Result<String> {
        let viewport = self.height.saturating_sub(3) as usize;
        app.results_scroll.viewport = viewport;
        app.downloads_scroll.viewport = viewport;
        self.terminal.draw(|frame| render(frame, app))?;
        Ok(String::from_utf8(self.output.0.take())?)
    }
}
