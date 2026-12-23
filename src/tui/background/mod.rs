//! Only the console owns a TTY. The session owns the app, queue lock and all
//! transfers until a normal exit or the last background job finishes.
mod display;
mod owner;
#[cfg(test)]
pub(super) mod testing;
mod wire;

use std::io::{ErrorKind, Write};
use std::os::unix::fs::MetadataExt;
use std::process::Stdio;

use anyhow::{Context, bail, ensure};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::Command;
use tokio::time::{sleep, timeout};

use super::*;
use wire::{MAX_FRAME, Open, Reply, VERSION, receive, send};

pub const OWNER_ARG: &str = "--internal-tui-owner";
const LIMIT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Detach {
    Attached,
    Checking(std::time::Instant),
    Refused(&'static str),
}

impl Detach {
    fn expire(&mut self) {
        if let Self::Checking(sent) = self
            && sent.elapsed() >= LIMIT
        {
            *self = Self::Refused("Нет ответа от очереди. Повторите B.");
        }
    }
}

fn uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn address() -> Result<String> {
    let path = config::state_path();
    let dir = path.parent().context("нет каталога очереди")?;
    std::fs::create_dir_all(dir)?;
    let meta = dir.metadata()?;
    // Linux abstract sockets disappear with the process, including after a crash.
    Ok(format!(
        "\0maxfetch-{}-{}-{}",
        uid(),
        meta.dev(),
        meta.ino()
    ))
}

fn same_user(stream: &UnixStream) -> Result<()> {
    ensure!(stream.peer_cred()?.uid() == uid(), "чужой сеанс maxfetch");
    Ok(())
}

async fn dial() -> Result<UnixStream> {
    let address = address()?;
    let mut child: Option<tokio::process::Child> = None;
    loop {
        match UnixStream::connect(&address).await {
            Ok(stream) => {
                same_user(&stream)?;
                return Ok(stream);
            }
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::ConnectionRefused | ErrorKind::NotFound
                ) => {}
            Err(err) => return Err(err.into()),
        }
        if let Some(owner) = &mut child {
            if let Some(status) = owner.try_wait()? {
                bail!("исполнитель очереди не запустился: {status}");
            }
            sleep(Duration::from_millis(25)).await;
        } else {
            child = Some(
                Command::new(std::env::current_exe()?)
                    .arg(OWNER_ARG)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()?,
            );
        }
    }
}

pub(super) async fn connect(config: Config) -> Result<()> {
    let mut terminal = ratatui::try_init()?;
    let outcome = async {
        // The owner draws the cursor commands. Track them locally for Terminal::drop.
        terminal.hide_cursor()?;
        let size = terminal.size()?;
        display::Display::validate(size.width, size.height)?;
        let mut socket = timeout(LIMIT, dial())
            .await
            .context("нет ответа от исполнителя очереди")??;
        match timeout(LIMIT, receive(&mut socket, 4096)).await?? {
            Reply::Ready(VERSION) => {}
            Reply::Error(error) => bail!(error),
            _ => bail!("несовместимая версия сеанса maxfetch"),
        }
        let open = Open {
            version: VERSION,
            width: size.width,
            height: size.height,
            config,
        };
        send(&mut socket, &open).await?;
        console(socket).await
    }
    .await;
    ratatui::restore();
    drop(terminal);
    match outcome? {
        Reply::Detached => {
            eprintln!("Загрузки продолжатся в фоне. Для возврата запустите maxfetch.")
        }
        Reply::Stopped => {}
        _ => bail!("неожиданный ответ исполнителя"),
    }
    Ok(())
}

async fn console(mut socket: UnixStream) -> Result<Reply> {
    let (mut rx, mut tx) = socket.split();
    let input = async {
        let mut events = EventStream::new();
        while let Some(event) = events.next().await {
            if let event @ (Event::Key(_) | Event::Resize(_, _)) = event? {
                send(&mut tx, &event).await?;
            }
        }
        bail!("терминал отключился");
    };
    let output = async {
        loop {
            match receive(&mut rx, MAX_FRAME)
                .await
                .context("связь с очередью прервана")?
            {
                Reply::Draw(text) => {
                    let mut stdout = std::io::stdout().lock();
                    stdout.write_all(text.as_bytes())?;
                    stdout.flush()?;
                }
                Reply::Error(error) => bail!(error),
                other => return Ok(other),
            }
        }
    };
    tokio::select! {
        result = input => result,
        result = output => result,
    }
}

pub async fn run_owner() -> Result<()> {
    rustix::process::setsid()?;
    let listener = UnixListener::bind(address()?)?;
    let (mut socket, open) = timeout(LIMIT, owner::accept(&listener)).await??;
    let (app, worker) = match open_session(open.config) {
        Ok(pair) => pair,
        Err(err) => {
            send(&mut socket, &Reply::Error(format!("{err:#}"))).await?;
            return Err(err);
        }
    };
    owner::serve(listener, socket, (open.width, open.height), app, worker).await
}
