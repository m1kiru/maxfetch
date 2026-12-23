use futures_util::stream;

use super::display::Display;
use super::*;

pub(super) async fn accept(listener: &UnixListener) -> Result<(UnixStream, Open)> {
    loop {
        let (mut socket, _) = listener.accept().await?;
        if same_user(&socket).is_err() {
            continue;
        }
        let handshake = async {
            send(&mut socket, &Reply::Ready(VERSION)).await?;
            let open: Open = receive(&mut socket, 1024 * 1024).await?;
            ensure!(open.version == VERSION, "несовместимая версия TUI");
            Display::validate(open.width, open.height)?;
            Ok::<_, anyhow::Error>(open)
        };
        // A failed handshake must not stop a detached queue.
        if let Ok(Ok(open)) = timeout(LIMIT, handshake).await {
            return Ok((socket, open));
        }
    }
}

async fn reject_extra(listener: &UnixListener) -> Result<()> {
    let (mut other, _) = listener.accept().await?;
    if same_user(&other).is_ok() {
        let message = Reply::Error("очередь уже открыта в другом терминале".into());
        let _ = send(&mut other, &message).await;
    }
    Ok(())
}

pub(in crate::tui) async fn serve(
    listener: UnixListener,
    mut socket: UnixStream,
    mut size: (u16, u16),
    mut app: App,
    mut worker: WorkerHandle,
) -> Result<()> {
    loop {
        attached(&listener, &mut socket, size, &mut app, &mut worker).await?;
        if app.should_quit {
            // The next invocation may start as soon as the console sees Stopped.
            drop(worker);
            drop(listener);
            return send(&mut socket, &Reply::Stopped).await;
        }
        send(&mut socket, &Reply::Detached).await?;
        drop(socket);
        let Some((next, open)) = detached(&listener, &mut app, &mut worker).await? else {
            return Ok(());
        };
        socket = next;
        size = (open.width, open.height);
        app.screen = Screen::Downloads;
        step(&mut app, &worker, UiEvent::Tick)?;
    }
}

async fn detached(
    listener: &UnixListener,
    app: &mut App,
    worker: &mut WorkerHandle,
) -> Result<Option<(UnixStream, Open)>> {
    let connection = accept(listener);
    tokio::pin!(connection);
    loop {
        tokio::select! {
            result = &mut connection => return result.map(Some),
            event = worker.events.recv() => match event {
                None | Some(WorkerEvent::Idle) => return Ok(None),
                Some(WorkerEvent::Failed(error)) => bail!(error),
                other => step(app, worker, UiEvent::Worker(other))?,
            }
        }
    }
}

async fn attached(
    listener: &UnixListener,
    socket: &mut UnixStream,
    size: (u16, u16),
    app: &mut App,
    worker: &mut WorkerHandle,
) -> Result<()> {
    let mut display = Display::new(size.0, size.1)?;
    let (rx, mut tx) = socket.split();
    let input = stream::try_unfold(rx, |mut rx| async move {
        let event: Event = receive(&mut rx, 1024).await?;
        Ok::<_, anyhow::Error>(Some((event, rx)))
    });
    tokio::pin!(input);
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    let mut connected = true;
    while !app.should_quit {
        app.detach.expire();
        let frame = display.draw(app)?;
        if !frame.is_empty() {
            send(&mut tx, &Reply::Draw(frame)).await?;
        }
        let event = tokio::select! {
            result = reject_extra(listener) => {
                result?;
                continue;
            }
            input = input.next() => match input.context("терминал отключился")?? {
                Event::Key(key) => UiEvent::Key(key),
                Event::Resize(w, h) if Display::validate(w, h).is_ok() => {
                    display = Display::new(w, h)?;
                    UiEvent::Tick
                }
                _ => continue,
            },
            event = worker.events.recv(), if connected => match event {
                Some(WorkerEvent::Background(sent, allowed)) => {
                    app.detach.expire();
                    if app.detach != Detach::Checking(sent) {
                        continue;
                    }
                    if allowed {
                        app.detach = Detach::Attached;
                        return Ok(());
                    }
                    let reason = if app.queue_paused {
                        "Очередь на паузе. Нажмите P."
                    } else {
                        "Нет активных загрузок или повторов."
                    };
                    app.detach = Detach::Refused(reason);
                    UiEvent::Worker(Some(WorkerEvent::Notice(reason.into())))
                }
                other => {
                    connected = other.is_some();
                    UiEvent::Worker(other)
                }
            },
            _ = tick.tick() => UiEvent::Tick,
        };
        step(app, worker, event)?;
    }
    Ok(())
}
